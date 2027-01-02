//! Build and return the ffmpeg export plan as plain command vectors.
//!
//! Precise mode  : `-ss AFTER -i`, re-encode with libx264/aac -> frame-accurate.
//!                Encoding parameters (bit depth, profile, level, colour tags,
//!                GOP, B-frames, audio layout) are read from the source and fed
//!                back, so the re-encode does not silently degrade 10-bit->8-bit.
//!                This is NOT bit-exact: only `-c copy` is.
//! Lossless mode : `-ss BEFORE -i` (input seek) with `-c copy`, snapped to a
//!                keyframe up front.
//!
//! This module only *constructs* commands and serialises the remapped subtitle
//! text. The actual process spawning and file IO happen in the Tauri command
//! layer, which also owns the temp work directory.

use std::collections::HashMap;
use std::path::Path;

use crate::checks::evaluate_encode;
use crate::model::{ExportMode, Project, Source};
use crate::presets::{
    resolve_profile, PROFILE_720P, PROFILE_720P_T1, PROFILE_720P_T2, PROFILE_720P_T3,
};
use crate::probe::{AudioParams, EncodeParams, FormatParams, VideoParams};
use crate::rate::plan_rate;
use crate::remap::{build_segments, preview_state};
use crate::srt::{to_vtt, write_srt};

pub struct ExportPlan {
    /// One full ffmpeg argv (including the binary) per segment.
    pub segment_commands: Vec<Vec<String>>,
    /// Concatenation command (includes the binary).
    pub concat_command: Vec<String>,
    /// Optional "mux subtitles into the video" command.
    pub embed_command: Option<Vec<String>>,
    /// The final video path ffmpeg will write (container may have been forced).
    pub output_video: String,
    /// group_id -> subtitle text (srt or vtt, per `subtitle_format`).
    pub subtitles: HashMap<String, String>,
    pub subtitle_format: String,
    pub warnings: Vec<String>,
    pub adaptive_tier: Option<String>,
    pub adaptive_reason: Option<String>,
}

fn sec(ms: i64) -> String {
    format!("{:.3}", ms as f64 / 1000.0)
}

fn source_keyint(source: &Source) -> i64 {
    let keys = &source.keyframes_ms;
    let fps = source.fps;
    if keys.len() < 3 || fps <= 0.0 {
        return 0;
    }
    let mut gaps: Vec<i64> = keys
        .windows(2)
        .filter_map(|w| if w[1] > w[0] { Some(w[1] - w[0]) } else { None })
        .collect();
    if gaps.is_empty() {
        return 0;
    }
    gaps.sort_unstable();
    let median = gaps[gaps.len() / 2];
    let frames = (median as f64 * fps / 1000.0).round() as i64;
    frames.max(12).min(600)
}

/// H.264 profile names are tied to bit depth; a mismatch makes ffmpeg fail.
///
/// Returns `None` when no `-profile:v` should be passed at all: the source
/// has no profile, or the pixel format is 4:2:2 / 4:4:4 (x264 has no profile
/// for those on 8-bit, and passing an empty profile makes ffmpeg fail with
/// exit code -22 "invalid profile"). The profile name is normalised to
/// lowercase first, because ffprobe / user input may capitalise it ("High").
fn compatible_profile(profile: &str, pix_fmt: &str) -> Option<String> {
    let profile = profile.trim().to_lowercase();
    if profile.is_empty() {
        return None;
    }
    let ten_bit = pix_fmt.contains("10");
    if pix_fmt.contains("422") || pix_fmt.contains("444") {
        return None;
    }
    if ten_bit {
        return if ["baseline", "main", "high", "high10"].contains(&profile.as_str()) {
            Some("high10".to_string())
        } else {
            None
        };
    }
    if ["high10", "high422", "high444"].contains(&profile.as_str()) {
        Some("high".to_string())
    } else {
        Some(profile)
    }
}

pub fn is_hw_encoder(codec: &str) -> bool {
    matches!(codec, "h264_nvenc" | "h264_amf" | "h264_qsv")
}

pub fn is_hw_compatible_pix_fmt(pix_fmt: &str) -> bool {
    let pf = pix_fmt.trim().to_ascii_lowercase();
    pf.is_empty() || pf == "yuv420p" || pf == "nv12"
}

fn codecs_match_container(ext: &str, vcodec: Option<&str>, acodec: Option<&str>) -> bool {
    let Some(vc) = vcodec.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) else {
        return false;
    };
    let ac = acodec.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    match ext {
        "mp4" | "m4v" | "mov" => {
            let v_ok = matches!(vc.as_str(), "h264" | "avc1" | "hevc" | "h265");
            let a_ok = match ac.as_deref() {
                None => true,
                Some("aac" | "mp3" | "ac3" | "eac3" | "alac") => true,
                _ => false,
            };
            v_ok && a_ok
        }
        "mkv" => {
            let v_ok = matches!(
                vc.as_str(),
                "h264" | "avc1" | "hevc" | "h265" | "vp9" | "av1" | "av01" | "mpeg4" | "mpeg2video"
            );
            let a_ok = match ac.as_deref() {
                None => true,
                Some("aac" | "opus" | "vorbis" | "mp3" | "ac3" | "eac3" | "flac" | "pcm_s16le" | "pcm_s24le") => true,
                _ => false,
            };
            v_ok && a_ok
        }
        _ => false,
    }
}

/// Build the full export plan. `info_by_source`/`bitrate_by_source` are keyed by
/// source id and pre-populated by the command layer via ffprobe.
#[allow(clippy::too_many_arguments)]
pub fn build_export_plan(
    project: &Project,
    output_path: &str,
    workdir: &str,
    ffmpeg_bin: &str,
    info_by_source: &HashMap<String, EncodeParams>,
    bitrate_by_source: &HashMap<String, (i64, i64)>,
) -> Result<ExportPlan, String> {
    build_export_plan_with_opts(
        project,
        output_path,
        workdir,
        ffmpeg_bin,
        info_by_source,
        bitrate_by_source,
        false,
    )
}

/// Build the full export plan with optional capability flags (e.g. `nvenc_aq`).
#[allow(clippy::too_many_arguments)]
pub fn build_export_plan_with_opts(
    project: &Project,
    output_path: &str,
    workdir: &str,
    ffmpeg_bin: &str,
    info_by_source: &HashMap<String, EncodeParams>,
    bitrate_by_source: &HashMap<String, (i64, i64)>,
    nvenc_aq: bool,
) -> Result<ExportPlan, String> {
    if project.clips.is_empty() {
        return Err("没有可导出的片段".to_string());
    }

    let profile = resolve_profile(
        &project.output.profile_mode,
        &project.output.encode,
        &project.output.preset,
        project.output.embed_subtitles,
    );
    let cfg = &profile.encode;
    let speed = &profile.speed;
    let embed_subtitles = profile.embed_subtitles;
    let mode = &project.output.mode;
    let segments = build_segments(project).map_err(|e| e.to_string())?;

    let container = crate::paths::forced_container(project, None);
    let mut output_path = output_path.to_string();
    if !container.is_empty() {
        output_path = Path::new(&output_path)
            .with_extension(container.as_str())
            .to_string_lossy()
            .to_string();
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut adaptive_tier: Option<String> = None;
    let mut adaptive_reason: Option<String> = None;
    let requested_container = if cfg.container == "mp4" || cfg.container == "mkv" {
        cfg.container.clone()
    } else {
        String::new()
    };
    if *mode == ExportMode::Lossless && !requested_container.is_empty() && requested_container == "mp4" && container == "mkv" {
        warnings.push(
            "无损模式下部分源片不是 MP4 容器，流拷贝无法安全写入 MP4；已自动改用 MKV 输出（画质不受影响）。".to_string(),
        );
    }

    // Evaluate warnings with the same rule engine as the settings panel.
    if let (Some(first), Some(info)) = (
        segments.first(),
        info_by_source.get(&segments[0].source_id),
    ) {
        let total_ms: i64 = segments.iter().map(|s| s.duration_ms).sum();
        let eval = evaluate_encode(
            info,
            cfg,
            total_ms,
            mode,
            segments.len() as i64,
            project.output.match_source_bitrate,
            &project.output.profile_mode,
        );
        for w in eval.warnings {
            if w.level == "warn" {
                warnings.push(format!("⚠ {}：{}", w.title, w.text));
            }
        }
        let _ = first;
    }

    let mut used_hw_encoders: Vec<String> = Vec::new();
    let mut segment_commands: Vec<Vec<String>> = Vec::new();
    let mut segment_exts: Vec<String> = Vec::new();
    let total = segments.len();

    for (i, seg) in segments.iter().enumerate() {
        let source = project.source(&seg.source_id).ok_or_else(|| format!("unknown source {}", seg.source_id))?;
        let source_ext = Path::new(&source.path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let ext = if !container.is_empty() {
            container.clone()
        } else if *mode == ExportMode::Precise || ["mp4", "m4v", "mov"].contains(&source_ext.as_str()) {
            "mp4".to_string()
        } else {
            "mkv".to_string()
        };
        let destination = format!("{}/seg_{:03}.{}", workdir, i, ext);
        let duration = seg.out_ms - seg.in_ms;

        let mut cmd: Vec<String> = vec![ffmpeg_bin.to_string(), "-y".into(), "-v".into(), "error".into()];

        if *mode == ExportMode::Precise {
            // Prefer the single ffprobe snapshot. The legacy bitrate map is
            // only a fallback for callers that predate `EncodeParams::*_bps`.
            let info: EncodeParams = info_by_source
                .get(&source.id)
                .cloned()
                .unwrap_or_else(|| {
                    let (vb, ab) = bitrate_by_source.get(&source.id).copied().unwrap_or((0, 0));
                    EncodeParams {
                        video: VideoParams { video_bps: vb, video_kbps: vb / 1000, ..Default::default() },
                        audio: AudioParams { audio_bps: ab, audio_kbps: ab / 1000, ..Default::default() },
                        format: FormatParams {
                            bitrate_bps: vb + ab,
                            bitrate_kbps: (vb + ab) / 1000,
                            ..Default::default()
                        },
                    }
                });
            let has_source_info = info_by_source.contains_key(&source.id);
            let no_filter_or_override = cfg.width == 0
                && cfg.height == 0
                && cfg.scale_mode.is_empty()
                && cfg.fps.is_empty()
                && cfg.pix_fmt.is_empty()
                && cfg.profile.is_empty()
                && cfg.level.is_empty()
                && cfg.gop == 0
                && cfg.bframes < 0
                && cfg.audio_codec != "none"
                && cfg.sample_rate == 0
                && cfg.channels == 0
                && cfg.audio_profile.is_empty();
            let no_rate_reencode = cfg.maxrate_kbps == 0
                && cfg.video_kbps == 0
                && cfg.bufsize_kbps == 0
                && cfg.rate_control != "bitrate";
            let is_full_zero_trim = total == 1
                && seg.in_ms == 0
                && source.duration_ms > 0
                && seg.out_ms >= source.duration_ms;
            let can_passthrough_copy = is_full_zero_trim
                && project.output.profile_mode == crate::presets::PROFILE_SOURCE
                && has_source_info
                && no_filter_or_override
                && no_rate_reencode
                && codecs_match_container(
                    &ext,
                    info.video.codec.as_deref(),
                    info.audio.codec.as_deref(),
                );

            let container_flags = if cfg.faststart && ["mp4", "m4v", "mov"].contains(&ext.as_str()) {
                vec!["-movflags".into(), "+faststart".into()]
            } else {
                vec![]
            };

            if can_passthrough_copy {
                warnings.push(
                    "ℹ 精准模式检测到完整零裁剪原画源片（profile=source，编码与容器兼容），已启用无损直通 -c copy（零画质损失）。".to_string(),
                );
                cmd.push("-i".into());
                cmd.push(source.path.clone());
                cmd.push("-map".into());
                cmd.push("0:v:0".into());
                cmd.push("-map".into());
                cmd.push("0:a:0?".into());
                cmd.push("-c".into());
                cmd.push("copy".into());
                cmd.extend(container_flags);
                cmd.push("-progress".into());
                cmd.push("pipe:1".into());
                cmd.push("-nostats".into());
                cmd.push(destination.clone());
                segment_exts.push(ext);
                segment_commands.push(cmd);
                continue;
            }

            let v = Some(&info.video);
            let a = Some(&info.audio);
            let mut resolved: HashMap<String, String> = HashMap::new();
            if let Some(v) = v {
                if v.supported {
                    for key in [
                        "pix_fmt", "profile", "level", "fps", "colorspace", "color_trc",
                        "color_primaries", "color_range",
                    ] {
                        if !profile.inherit_source_profile && (key == "profile" || key == "level") {
                            continue;
                        }
                        let val = match key {
                            "pix_fmt" => v.pix_fmt.clone(),
                            "profile" => v.profile.clone(),
                            "level" => v.level.clone(),
                            "fps" => v.fps.clone(),
                            "colorspace" => v.colorspace.clone(),
                            "color_trc" => v.color_trc.clone(),
                            "color_primaries" => v.color_primaries.clone(),
                            "color_range" => v.color_range.clone(),
                            _ => None,
                        };
                        if let Some(val) = val.filter(|s| !s.trim().is_empty()) {
                            resolved.insert(key.into(), val);
                        }
                    }
                    if v.b_frames > 0 {
                        resolved.insert("bf".into(), v.b_frames.to_string());
                    }
                    let keyint = source_keyint(source);
                    if keyint > 0 {
                        resolved.insert("g".into(), keyint.to_string());
                    }
                } else {
                    resolved.insert("pix_fmt".into(), "yuv420p".into());
                    warnings.push(format!(
                        "源 {} 的编码格式（{}）无法原样回填，已改用标准 H.264 8-bit 重编码。",
                        Path::new(&source.path).file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        v.codec.clone().unwrap_or_default()
                    ));
                }
            }
            for (key, value) in [("pix_fmt", &cfg.pix_fmt), ("profile", &cfg.profile), ("level", &cfg.level), ("fps", &cfg.fps)] {
                if !value.is_empty() {
                    resolved.insert(key.into(), value.clone());
                }
            }
            if cfg.gop > 0 {
                resolved.insert("g".into(), cfg.gop.to_string());
            }
            if cfg.bframes >= 0 {
                resolved.insert("bf".into(), cfg.bframes.to_string());
            }

            let mut scale_expr = String::new();
            let is_720p_preset = matches!(
                project.output.profile_mode.as_str(),
                PROFILE_720P | PROFILE_720P_T1 | PROFILE_720P_T2 | PROFILE_720P_T3
            );
            if cfg.scale_mode == "height" && cfg.height > 0 {
                let src_h = v.map(|v| v.height).unwrap_or(0);
                if is_720p_preset && src_h > 0 && src_h < cfg.height {
                    warnings.push(format!(
                        "源 {} 本身只有 {}p，720p 预设不会把它放大（放大只是白占空间）。",
                        Path::new(&source.path).file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        src_h
                    ));
                } else {
                    scale_expr = format!("-2:{}", cfg.height);
                }
            } else if cfg.scale_mode == "width" && cfg.width > 0 {
                scale_expr = format!("{}:-2", cfg.width);
            } else if cfg.width > 0 && cfg.height > 0 {
                scale_expr = format!("{}:{}", cfg.width, cfg.height);
            }
            if !scale_expr.is_empty() {
                resolved.insert("scale".into(), scale_expr);
            }

            let requested_encoder = if cfg.video_codec == "libx264"
                || cfg.video_codec == "libx265"
                || is_hw_encoder(&cfg.video_codec)
            {
                cfg.video_codec.clone()
            } else {
                "libx264".into()
            };
            let out_pix_fmt = resolved.get("pix_fmt").map(|s| s.as_str()).unwrap_or("");
            let encoder = if is_hw_encoder(&requested_encoder) && !is_hw_compatible_pix_fmt(out_pix_fmt) {
                warnings.push(format!(
                    "输出像素格式 {} 不受硬件编码器 {}（仅支持 8-bit yuv420p/nv12）支持，已自动改用 libx264。",
                    out_pix_fmt, requested_encoder
                ));
                "libx264".to_string()
            } else {
                requested_encoder
            };
            if is_hw_encoder(&encoder) && !used_hw_encoders.contains(&encoder) {
                let hw_encoder_name = match encoder.as_str() {
                    "h264_nvenc" => "NVIDIA NVENC",
                    "h264_amf" => "AMD AMF",
                    "h264_qsv" => "Intel QSV",
                    _ => encoder.as_str(),
                };
                warnings.push(format!("⚡ 已启用 {} 硬件加速极速转码", hw_encoder_name));
                used_hw_encoders.push(encoder.clone());
            }
            let mut video_options: Vec<String> = vec!["-c:v".into(), encoder.clone()];
            if encoder == "h264_nvenc" {
                video_options.push("-preset".into());
                video_options.push("p5".into());
                if nvenc_aq {
                    video_options.push("-spatial-aq".into());
                    video_options.push("1".into());
                    video_options.push("-temporal-aq".into());
                    video_options.push("1".into());
                    video_options.push("-rc-lookahead".into());
                    video_options.push("20".into());
                }
            } else if encoder == "h264_amf" {
                video_options.push("-quality".into());
                video_options.push("quality".into());
            } else if encoder == "h264_qsv" {
                video_options.push("-preset".into());
                video_options.push("medium".into());
            } else {
                video_options.push("-preset".into());
                video_options.push(speed.clone());
            }
            let mut pairs: Vec<(&str, &str)> = vec![
                ("-pix_fmt", "pix_fmt"),
                ("-r", "fps"),
                ("-colorspace", "colorspace"),
                ("-color_trc", "color_trc"),
                ("-color_primaries", "color_primaries"),
                ("-color_range", "color_range"),
            ];
            if encoder == "libx264" {
                // Never pass an empty -profile:v to ffmpeg: compatible_profile
                // returns None when no profile applies (no profile, 4:2:2 /
                // 4:4:4, or an unsupported 10-bit profile) — drop the key
                // instead of inserting "".
                match compatible_profile(
                    resolved.get("profile").map(|s| s.as_str()).unwrap_or(""),
                    resolved.get("pix_fmt").map(|s| s.as_str()).unwrap_or(""),
                ) {
                    Some(p) => {
                        resolved.insert("profile".into(), p);
                    }
                    None => {
                        resolved.remove("profile");
                    }
                }
                pairs = vec![
                    ("-profile:v", "profile"),
                    ("-level:v", "level"),
                    ("-pix_fmt", "pix_fmt"),
                    ("-r", "fps"),
                    ("-colorspace", "colorspace"),
                    ("-color_trc", "color_trc"),
                    ("-color_primaries", "color_primaries"),
                    ("-color_range", "color_range"),
                ];
                if let Some(bf) = resolved.get("bf") {
                    video_options.push("-bf".into());
                    video_options.push(bf.clone());
                }
                if let Some(g) = resolved.get("g") {
                    video_options.push("-g".into());
                    video_options.push(g.clone());
                }
            }
            for (flag, key) in pairs {
                // Never pass an empty option value to ffmpeg (e.g. an empty
                // profile/level/pix_fmt/fps): ffmpeg rejects it with -22.
                if let Some(val) = resolved.get(key) {
                    if val.is_empty() {
                        continue;
                    }
                    video_options.push(flag.into());
                    video_options.push(val.clone());
                }
            }
            if let Some(scale) = resolved.get("scale") {
                video_options.push("-vf".into());
                video_options.push(format!("scale={}:flags=lanczos", scale));
            }

            // ONE decision drives both the settings-page estimate and this
            // command. There is deliberately no `else -> CRF 18` fallback:
            // that fallback was the 4x size explosion on low-bitrate sources.
            let rate = plan_rate(
                &info,
                cfg,
                project.output.match_source_bitrate,
                &project.output.profile_mode,
                mode,
                project.output.crf,
            );
            if let Some(bps) = rate.video_bps {
                video_options.push("-b:v".into());
                video_options.push(bps.to_string());
            } else if encoder == "h264_nvenc" {
                video_options.push("-rc:v".into());
                video_options.push("vbr".into());
                video_options.push("-cq:v".into());
                video_options.push(rate.crf.to_string());
                video_options.push("-b:v".into());
                video_options.push("0".into());
            } else if encoder == "h264_amf" {
                if let Some(cap) = rate.maxrate_kbps {
                    // AMD AMF 的 -rc cqp 会直接忽略 -maxrate/-bufsize 导致体积失控；
                    // 存在峰值上限时改用 vbr_peak 并同时传入 -b:v 与 -maxrate/-bufsize，
                    // 严格保证 target <= cap，避免低码率上限时 TargetBitrate > PeakBitrate 倒挂。
                    let target = ((cap as f64 * 0.82).round() as i64).clamp(1, cap.max(1));
                    video_options.push("-rc".into());
                    video_options.push("vbr_peak".into());
                    video_options.push("-b:v".into());
                    video_options.push(format!("{}k", target));
                } else {
                    video_options.push("-rc".into());
                    video_options.push("cqp".into());
                    video_options.push("-qp_i".into());
                    video_options.push(rate.crf.to_string());
                    video_options.push("-qp_p".into());
                    video_options.push(rate.crf.to_string());
                    video_options.push("-b:v".into());
                    video_options.push("0".into());
                }
            } else if encoder == "h264_qsv" {
                video_options.push("-global_quality".into());
                video_options.push(rate.crf.to_string());
            } else {
                video_options.push("-crf".into());
                video_options.push(rate.crf.to_string());
            }
            if let Some(cap) = rate.maxrate_kbps {
                video_options.push("-maxrate".into());
                video_options.push(format!("{}k", cap));
                if let Some(buf) = rate.bufsize_kbps {
                    video_options.push("-bufsize".into());
                    video_options.push(format!("{}k", buf));
                }
            }
            if adaptive_tier.is_none() && rate.adaptive_tier.is_some() {
                adaptive_tier = rate.adaptive_tier.clone();
                adaptive_reason = rate.adaptive_reason.clone();
                if let (Some(tier), Some(reason)) = (&adaptive_tier, &adaptive_reason) {
                    warnings.push(format!("ℹ 720p 自适应算法决策：命中【{}】（{}）", tier, reason));
                }
            }

            let (audio_map, audio_options) = match cfg.audio_codec.as_str() {
                "none" => (vec!["-an".into()], vec!["-an".into()]),
                "copy" => (vec!["-map".into(), "0:a:0?".into()], vec!["-c:a".into(), "copy".into()]),
                _ => {
                    let mut map = vec!["-map".into(), "0:a:0?".into()];
                    let mut opt = vec!["-c:a".into(), "aac".into()];
                    let ap = if !cfg.audio_profile.is_empty() {
                        Some(cfg.audio_profile.clone())
                    } else {
                        a.and_then(|a| {
                            let is_aac = a
                                .codec
                                .as_deref()
                                .map(|c| c.eq_ignore_ascii_case("aac"))
                                .unwrap_or(false);
                            if !is_aac {
                                return None;
                            }
                            let p = a.profile.as_deref()?;
                            let ok = matches!(
                                p.to_ascii_lowercase().as_str(),
                                "aac_low" | "aac_main"
                            );
                            if ok { Some(p.to_string()) } else { None }
                        })
                    };
                    let ar = if cfg.sample_rate > 0 {
                        Some(cfg.sample_rate)
                    } else {
                        a.and_then(|a| a.sample_rate)
                    };
                    let ac = if cfg.channels > 0 {
                        Some(cfg.channels)
                    } else {
                        a.and_then(|a| a.channels)
                    };
                    if let Some(ap) = ap {
                        opt.push("-profile:a".into());
                        opt.push(ap);
                    }
                    if let Some(ar) = ar {
                        opt.push("-ar".into());
                        opt.push(ar.to_string());
                    }
                    if let Some(ac) = ac {
                        opt.push("-ac".into());
                        opt.push(ac.to_string());
                    }
                    if let Some(bps) = rate.audio_bps {
                        opt.push("-b:a".into());
                        opt.push(bps.to_string());
                    } else {
                        opt.push("-b:a".into());
                        opt.push("192k".into());
                    }
                    (map, opt)
                }
            };

            let container_flags = if cfg.faststart && ["mp4", "m4v", "mov"].contains(&ext.as_str()) {
                vec!["-movflags".into(), "+faststart".into()]
            } else {
                vec![]
            };

            const HYBRID_PRE_SEEK_MS: i64 = 10_000;
            if seg.in_ms > HYBRID_PRE_SEEK_MS {
                let pre_ms = seg.in_ms - HYBRID_PRE_SEEK_MS;
                cmd.push("-ss".into());
                cmd.push(sec(pre_ms));
                cmd.push("-i".into());
                cmd.push(source.path.clone());
                cmd.push("-ss".into());
                cmd.push(sec(seg.in_ms - pre_ms));
            } else {
                cmd.push("-i".into());
                cmd.push(source.path.clone());
                cmd.push("-ss".into());
                cmd.push(sec(seg.in_ms));
            }
            cmd.push("-t".into());
            cmd.push(sec(duration));
            cmd.push("-map".into());
            cmd.push("0:v:0".into());
            cmd.extend(audio_map);
            cmd.extend(video_options);
            cmd.extend(audio_options);
            cmd.extend(container_flags);
            cmd.push("-progress".into());
            cmd.push("pipe:1".into());
            cmd.push("-nostats".into());
            cmd.push(destination.clone());
        } else {
            // Lossless stream copy. Plain input-seek command: no -avoid_negative_ts,
            // no -fflags +genpts (those break the snapped keyframe).
            let shift = seg.requested_in_ms - seg.in_ms;
            if shift > 0 {
                warnings.push(format!(
                    "片段 {}: 无损流拷贝只能从关键帧开始，起点由 {}ms 提前到 {}ms（{}ms）。视频与字幕已同时按该起点处理，不会错位。",
                    i + 1, seg.requested_in_ms, seg.in_ms, shift
                ));
            }
            let container_options = if cfg.faststart && ["mp4", "m4v", "mov"].contains(&ext.as_str()) {
                vec!["-movflags".into(), "+faststart".into()]
            } else {
                vec![]
            };
            cmd.push("-ss".into());
            cmd.push(sec(seg.in_ms));
            cmd.push("-i".into());
            cmd.push(source.path.clone());
            cmd.push("-t".into());
            cmd.push(sec(duration));
            cmd.push("-map".into());
            cmd.push("0:v:0".into());
            cmd.push("-map".into());
            cmd.push("0:a?".into());
            cmd.push("-c".into());
            cmd.push("copy".into());
            cmd.extend(container_options);
            cmd.push("-progress".into());
            cmd.push("pipe:1".into());
            cmd.push("-nostats".into());
            cmd.push(destination.clone());
        }

        let _ = total;
        segment_exts.push(ext);
        segment_commands.push(cmd);
    }

    let state = preview_state(project).map_err(|e| e.to_string())?;
    let sub_fmt = if cfg.subtitle_format == "vtt" { "vtt" } else { "srt" };
    let mut subtitles: HashMap<String, String> = HashMap::new();
    for (group, cues) in &state.groups {
        let text = if sub_fmt == "vtt" {
            to_vtt(cues)
        } else {
            write_srt(cues)
        };
        subtitles.insert(group.clone(), text);
    }

    // Concatenation
    let mut concat = vec![ffmpeg_bin.to_string(), "-y".into(), "-v".into(), "error".into()];
    let is_mp4 = output_path.to_lowercase().ends_with(".mp4")
        || output_path.to_lowercase().ends_with(".m4v")
        || output_path.to_lowercase().ends_with(".mov");
    let faststart = if is_mp4 { vec!["-movflags".into(), "+faststart".into()] } else { vec![] };
    if segment_commands.len() == 1 {
        let seg_ext = segment_exts
            .first()
            .cloned()
            .unwrap_or_else(|| if !container.is_empty() { container.clone() } else { "mp4".into() });
        concat.extend(vec![
            "-i".into(),
            format!("{}/seg_000.{}", workdir, seg_ext),
            "-c".into(),
            "copy".into(),
        ]);
        concat.extend(faststart);
        concat.push(output_path.clone());
    } else {
        let list_path = format!("{}/_concat_list.txt", workdir);
        // The list is written by the command layer; plan records its path.
        concat.extend(vec![
            "-f".into(),
            "concat".into(),
            "-safe".into(),
            "0".into(),
            "-i".into(),
            list_path,
            "-c".into(),
            "copy".into(),
        ]);
        concat.extend(faststart);
        concat.push(output_path.clone());
    }

    // Embedding is performed by the command layer after concat; the plan only
    // notes that the resolved profile requested it.
    let _ = embed_subtitles;
    let embed_command: Option<Vec<String>> = None;
    let _ = &embed_command;

    Ok(ExportPlan {
        segment_commands,
        concat_command: concat,
        embed_command: None,
        output_video: output_path,
        subtitles,
        subtitle_format: sub_fmt.to_string(),
        warnings,
        adaptive_tier,
        adaptive_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Clip, EncodeCfg, OutputCfg, Source};
    use crate::probe::{AudioParams, EncodeParams, FormatParams, VideoParams};
    use std::collections::HashMap;

    fn project() -> Project {
        let mut p = Project::default();
        p.sources.push(Source {
            id: "s1".into(),
            path: "D:/videos/x.mp4".into(),
            duration_ms: 10_000,
            fps: 30.0,
            bitrate_bps: 8_000_000,
            keyframes_ms: vec![0, 5000],
        });
        p.clips.push(Clip {
            id: "c1".into(),
            source_id: "s1".into(),
            start: crate::model::Boundary::at_time(1000, 0),
            end: crate::model::Boundary::at_time(4000, 0),
            track_ids: vec![],
            label: "clip".into(),
        });
        p
    }

    fn info() -> EncodeParams {
        EncodeParams {
            video: VideoParams {
                codec: Some("h264".into()),
                supported: true,
                profile: Some("high".into()),
                level: Some("4.0".into()),
                pix_fmt: Some("yuv420p".into()),
                fps: Some("30/1".into()),
                fps_float: 30.0,
                width: 1920,
                height: 1080,
                video_kbps: 8000,
                b_frames: 3,
                ..Default::default()
            },
            audio: AudioParams {
                codec: Some("aac".into()),
                sample_rate: Some(48000),
                channels: Some(2),
                profile: Some("aac_low".into()),
                audio_kbps: 192,
                audio_bps: 192_000,
            },
            format: FormatParams::default(),
        }
    }

    #[test]
    fn builds_precise_segment_command() {
        let mut p = project();
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let mut bitrates = HashMap::new();
        bitrates.insert("s1".into(), (8_000_000i64, 192_000i64));
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &bitrates).unwrap();
        assert_eq!(plan.segment_commands.len(), 1);
        let cmd = &plan.segment_commands[0];
        assert!(cmd.contains(&"libx264".to_string()));
        assert!(cmd.contains(&"-ss".to_string()));
        assert!(cmd.contains(&"1.000".to_string()));
        assert!(cmd.contains(&"3.000".to_string())); // duration 4000-1000
        assert_eq!(plan.subtitle_format, "srt");
    }

    #[test]
    fn precise_hybrid_seek_for_late_segment() {
        let mut p = project();
        p.sources[0].duration_ms = 2_000_000;
        p.clips[0].start = crate::model::Boundary::at_time(1_759_559, 0);
        p.clips[0].end = crate::model::Boundary::at_time(1_843_642, 0);
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let mut bitrates = HashMap::new();
        bitrates.insert("s1".into(), (8_000_000i64, 192_000i64));
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &bitrates).unwrap();
        let cmd = &plan.segment_commands[0];
        let ii = cmd.iter().position(|c| c == "-i").unwrap();
        let ss_positions: Vec<usize> = cmd
            .iter()
            .enumerate()
            .filter_map(|(idx, tok)| if tok == "-ss" { Some(idx) } else { None })
            .collect();
        assert_eq!(ss_positions.len(), 2, "expected pre-seek and post-seek -ss: {cmd:?}");
        assert!(ss_positions[0] < ii && ss_positions[1] > ii);
        assert_eq!(cmd[ss_positions[0] + 1], "1749.559");
        assert_eq!(cmd[ss_positions[1] + 1], "10.000");
        assert_eq!(value_after(cmd, "-t"), "84.083");
    }

    #[test]
    fn precise_boundary_10s_keeps_output_seek() {
        let mut p = project();
        p.sources[0].duration_ms = 30_000;
        p.clips[0].start = crate::model::Boundary::at_time(10_000, 0);
        p.clips[0].end = crate::model::Boundary::at_time(15_000, 0);
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let mut bitrates = HashMap::new();
        bitrates.insert("s1".into(), (8_000_000i64, 192_000i64));
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &bitrates).unwrap();
        let cmd = &plan.segment_commands[0];
        let ii = cmd.iter().position(|c| c == "-i").unwrap();
        let ss_positions: Vec<usize> = cmd
            .iter()
            .enumerate()
            .filter_map(|(idx, tok)| if tok == "-ss" { Some(idx) } else { None })
            .collect();
        assert_eq!(ss_positions.len(), 1);
        assert!(ss_positions[0] > ii);
        assert_eq!(cmd[ss_positions[0] + 1], "10.000");
    }

    #[test]
    fn precise_mixed_multi_segment_hybrid_and_output_seek() {
        let mut p = project();
        p.sources[0].duration_ms = 120_000;
        let mut late = p.clips[0].clone();
        late.id = "c2".into();
        late.start = crate::model::Boundary::at_time(60_000, 0);
        late.end = crate::model::Boundary::at_time(75_000, 0);
        p.clips.push(late);
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let mut bitrates = HashMap::new();
        bitrates.insert("s1".into(), (8_000_000i64, 192_000i64));
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &bitrates).unwrap();
        assert_eq!(plan.segment_commands.len(), 2);
        let c0 = &plan.segment_commands[0];
        let c1 = &plan.segment_commands[1];
        assert_eq!(c0.iter().filter(|t| t.as_str() == "-ss").count(), 1);
        assert_eq!(c1.iter().filter(|t| t.as_str() == "-ss").count(), 2);
        assert_eq!(value_after(c1, "-ss"), "50.000");
    }

    #[test]
    fn lossless_snaps_and_uses_input_seek() {
        let mut p = project();
        p.output.mode = ExportMode::Lossless;
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let mut bitrates = HashMap::new();
        bitrates.insert("s1".into(), (8_000_000i64, 192_000i64));
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &bitrates).unwrap();
        let cmd = &plan.segment_commands[0];
        // input seek: -ss appears BEFORE -i
        let ss = cmd.iter().position(|c| c == "-ss").unwrap();
        let ii = cmd.iter().position(|c| c == "-i").unwrap();
        assert!(ss < ii, "lossless must use input seek (-ss before -i)");
        assert!(cmd.contains(&"copy".to_string()));
    }

    #[test]
    fn no_clips_errors() {
        let p = Project::default();
        let infos = HashMap::new();
        let bitrates = HashMap::new();
        let r = build_export_plan(&p, "out.mp4", "w", "ffmpeg", &infos, &bitrates);
        assert!(r.is_err());
    }

    fn info_with(profile: Option<&str>, pix_fmt: &str) -> EncodeParams {
        let mut i = info();
        i.video.profile = profile.map(|s| s.to_string());
        i.video.pix_fmt = Some(pix_fmt.to_string());
        i
    }

    fn plan_cmd(profile: Option<&str>, pix_fmt: &str) -> Vec<String> {
        let p = project();
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info_with(profile, pix_fmt));
        let mut bitrates = HashMap::new();
        bitrates.insert("s1".into(), (8_000_000i64, 192_000i64));
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &bitrates).unwrap();
        assert_eq!(plan.segment_commands.len(), 1);
        plan.segment_commands[0].clone()
    }

    fn assert_no_empty_args(cmd: &[String]) {
        assert!(
            !cmd.iter().any(|a| a.is_empty()),
            "ffmpeg command must never contain an empty argument: {cmd:?}"
        );
    }

    #[test]
    fn compatible_profile_cases() {
        assert_eq!(compatible_profile("", "yuv420p"), None);
        assert_eq!(compatible_profile("high", "yuv422p"), None);
        assert_eq!(compatible_profile("high422", "yuv422p"), None);
        assert_eq!(compatible_profile("high444", "yuv444p"), None);
        assert_eq!(compatible_profile("high", "yuv420p10le"), Some("high10".into()));
        assert_eq!(compatible_profile("high422", "yuv420p10le"), None);
        // ffprobe / user input may capitalise the profile name.
        assert_eq!(compatible_profile("High", "yuv420p"), Some("high".into()));
        assert_eq!(compatible_profile("HIGH", "yuv420p"), Some("high".into()));
        assert_eq!(compatible_profile("high", "yuv420p"), Some("high".into()));
    }

    #[test]
    fn yuv422p_export_omits_profile_flag() {
        // Regression test for the reported -22 failure: a yuv422p source
        // (profile "High 4:2:2") used to produce `-profile:v ""`.
        let cmd = plan_cmd(Some("high422"), "yuv422p");
        assert_no_empty_args(&cmd);
        assert!(!cmd.contains(&"-profile:v".to_string()), "422 must not pass -profile:v: {cmd:?}");
    }

    #[test]
    fn empty_profile_export_omits_profile_flag() {
        // A source with no profile (ffprobe reports none) must not pass
        // `-profile:v ""` either.
        let cmd = plan_cmd(None, "yuv420p");
        assert_no_empty_args(&cmd);
        assert!(!cmd.contains(&"-profile:v".to_string()), "empty profile must not pass -profile:v: {cmd:?}");
    }

    #[test]
    fn capitalised_profile_is_lowercased() {
        let cmd = plan_cmd(Some("High"), "yuv420p");
        assert_no_empty_args(&cmd);
        let pos = cmd.iter().position(|a| a == "-profile:v").expect("profile flag expected");
        assert_eq!(cmd[pos + 1], "high");
    }

    #[test]
    fn ten_bit_export_uses_high10() {
        let cmd = plan_cmd(Some("high"), "yuv420p10le");
        assert_no_empty_args(&cmd);
        let pos = cmd.iter().position(|a| a == "-profile:v").expect("profile flag expected");
        assert_eq!(cmd[pos + 1], "high10");
    }

    #[test]
    fn normal_yuv420p_high_keeps_profile() {
        let cmd = plan_cmd(Some("high"), "yuv420p");
        assert_no_empty_args(&cmd);
        let pos = cmd.iter().position(|a| a == "-profile:v").expect("profile flag expected");
        assert_eq!(cmd[pos + 1], "high");
    }

    /// The exact shape of the AV1/Opus VLOG that reproduced "转码后反而变大".
    fn av1_info() -> EncodeParams {
        EncodeParams {
            video: VideoParams {
                codec: Some("av1".into()),
                supported: false,
                pix_fmt: Some("yuv420p".into()),
                fps: Some("30/1".into()),
                fps_float: 30.0,
                width: 1280,
                height: 720,
                video_bps: 677_123,
                video_kbps: 677,
                ..Default::default()
            },
            audio: AudioParams {
                codec: Some("opus".into()),
                sample_rate: Some(48000),
                channels: Some(2),
                audio_bps: 128_456,
                audio_kbps: 128,
                ..Default::default()
            },
            format: FormatParams {
                bitrate_bps: 805_579,
                bitrate_kbps: 805,
                ..Default::default()
            },
        }
    }

    fn cmd_for(profile_mode: &str, i: EncodeParams) -> (Vec<String>, Vec<String>) {
        let mut p = project();
        p.output.profile_mode = profile_mode.to_string();
        let mut infos = HashMap::new();
        infos.insert("s1".into(), i);
        // Deliberately EMPTY legacy bitrate map: the exporter must no longer
        // depend on the buggy second parser.
        let plan = build_export_plan(
            &p,
            "D:/out/clip.mp4",
            "D:/tmp/work",
            "ffmpeg",
            &infos,
            &HashMap::new(),
        )
        .unwrap();
        (plan.segment_commands[0].clone(), plan.warnings.clone())
    }

    fn value_after(cmd: &[String], flag: &str) -> String {
        let pos = cmd.iter().position(|a| a == flag).unwrap_or_else(|| panic!("missing {flag}: {cmd:?}"));
        cmd[pos + 1].clone()
    }

    #[test]
    fn low_bitrate_source_profile_never_silently_uses_crf18() {
        let (cmd, warnings) = cmd_for("source", av1_info());
        assert!(!cmd.contains(&"-crf".to_string()), "must not fall back to CRF: {cmd:?}");
        assert_eq!(value_after(&cmd, "-b:v"), "677123");
        assert_eq!(value_after(&cmd, "-maxrate"), "677k");
        assert_eq!(value_after(&cmd, "-b:a"), "128456");
        assert!(warnings.iter().any(|w| w.contains("高效编码")));
    }

    #[test]
    fn builtin_720p_uses_tier_preset_on_av1_source() {
        let (cmd, _) = cmd_for("builtin_720p", av1_info());
        assert_eq!(value_after(&cmd, "-crf"), "28"); // 720p 677k AV1 动态源片自动匹配 T1 防马赛克 (CRF 28)
        assert_eq!(value_after(&cmd, "-maxrate"), "1100k"); // T1 1100k 峰值
        assert_eq!(value_after(&cmd, "-bufsize"), "2200k"); // T1 2200k 缓冲
        assert_eq!(value_after(&cmd, "-b:a"), "96000");

        let (cmd_t1, _) = cmd_for("builtin_720p_t1", av1_info());
        assert_eq!(value_after(&cmd_t1, "-crf"), "28"); // T1 一档防马赛克 (CRF 28)
        assert_eq!(value_after(&cmd_t1, "-maxrate"), "1100k"); // T1 1100k 峰值
        assert_eq!(value_after(&cmd_t1, "-bufsize"), "2200k"); // T1 2200k 缓冲区

        let (cmd_t2, _) = cmd_for("builtin_720p_t2", av1_info());
        assert_eq!(value_after(&cmd_t2, "-crf"), "28"); // T2 二档标准主力 (CRF 28)
        assert_eq!(value_after(&cmd_t2, "-maxrate"), "950k"); // T2 950k
        assert_eq!(value_after(&cmd_t2, "-bufsize"), "1800k"); // T2 1800k

        let (cmd_t3, _) = cmd_for("builtin_720p_t3", av1_info());
        assert_eq!(value_after(&cmd_t3, "-crf"), "29"); // T3 三档极致紧凑 (CRF 29)
        assert_eq!(value_after(&cmd_t3, "-maxrate"), "900k"); // T3 900k
        assert_eq!(value_after(&cmd_t3, "-bufsize"), "1700k"); // T3 1700k
    }

    #[test]
    fn builtin_720p_keeps_recipe_on_high_bitrate_source() {
        let (cmd, _) = cmd_for("builtin_720p", info());
        assert_eq!(value_after(&cmd, "-crf"), "28"); // 1080p 优质大片自动升级 T1 防马赛克 (CRF 28)
        assert_eq!(value_after(&cmd, "-maxrate"), "1100k");
        assert_eq!(value_after(&cmd, "-bufsize"), "2200k");
    }

    #[test]
    fn gpu_encoders_generate_correct_rate_control_flags() {
        // 1. NVIDIA NVENC (CRF mode)
        let mut p_nvenc = project();
        p_nvenc.output.profile_mode = "custom".into();
        p_nvenc.output.match_source_bitrate = false;
        p_nvenc.output.encode.rate_control = "crf".into();
        p_nvenc.output.encode.video_codec = "h264_nvenc".into();
        p_nvenc.output.encode.crf = 26;
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let mut rates = HashMap::new();
        rates.insert("s1".into(), (info().video.video_bps, info().audio.audio_bps));
        let plan_nvenc = build_export_plan(&p_nvenc, "out.mp4", "tmp", "ffmpeg", &infos, &rates).unwrap();
        let cmd_nvenc = &plan_nvenc.segment_commands[0];
        assert_eq!(value_after(cmd_nvenc, "-c:v"), "h264_nvenc");
        assert_eq!(value_after(cmd_nvenc, "-preset"), "p5");
        assert_eq!(value_after(cmd_nvenc, "-rc:v"), "vbr");
        assert_eq!(value_after(cmd_nvenc, "-cq:v"), "26");
        assert!(plan_nvenc.warnings.iter().any(|w| w.contains("NVIDIA NVENC")));

        // 2. AMD AMF (CRF mode)
        let mut p_amf = project();
        p_amf.output.profile_mode = "custom".into();
        p_amf.output.match_source_bitrate = false;
        p_amf.output.encode.rate_control = "crf".into();
        p_amf.output.encode.video_codec = "h264_amf".into();
        p_amf.output.encode.crf = 27;
        let plan_amf = build_export_plan(&p_amf, "out.mp4", "tmp", "ffmpeg", &infos, &rates).unwrap();
        let cmd_amf = &plan_amf.segment_commands[0];
        assert_eq!(value_after(cmd_amf, "-c:v"), "h264_amf");
        assert_eq!(value_after(cmd_amf, "-quality"), "quality");
        assert_eq!(value_after(cmd_amf, "-rc"), "cqp");
        assert_eq!(value_after(cmd_amf, "-qp_i"), "27");
        assert_eq!(value_after(cmd_amf, "-qp_p"), "27");
        assert!(plan_amf.warnings.iter().any(|w| w.contains("AMD AMF")));

        // 2b. AMD AMF (capped VBR peak: T1 1100k)
        let mut p_amf_t1 = project();
        p_amf_t1.output.profile_mode = "builtin_720p_t1".into();
        p_amf_t1.output.encode.video_codec = "h264_amf".into();
        let plan_amf_t1 = build_export_plan(&p_amf_t1, "out.mp4", "tmp", "ffmpeg", &infos, &rates).unwrap();
        let cmd_amf_t1 = &plan_amf_t1.segment_commands[0];
        assert_eq!(value_after(cmd_amf_t1, "-c:v"), "h264_amf");
        assert_eq!(value_after(cmd_amf_t1, "-rc"), "vbr_peak");
        assert_eq!(value_after(cmd_amf_t1, "-b:v"), "902k");
        assert_eq!(value_after(cmd_amf_t1, "-maxrate"), "1100k");
        assert_eq!(value_after(cmd_amf_t1, "-bufsize"), "2200k");
        assert!(!cmd_amf_t1.iter().any(|a| a == "-qp_i" || a == "-qp_p" || a == "cqp"));

        // 2c. AMD AMF (low cap < 350: target must never exceed maxrate)
        let mut p_amf_low = project();
        p_amf_low.output.profile_mode = "custom".into();
        p_amf_low.output.match_source_bitrate = false;
        p_amf_low.output.encode.rate_control = "crf".into();
        p_amf_low.output.encode.video_codec = "h264_amf".into();
        p_amf_low.output.encode.crf = 28;
        p_amf_low.output.encode.maxrate_kbps = 250;
        let plan_amf_low = build_export_plan(&p_amf_low, "out.mp4", "tmp", "ffmpeg", &infos, &rates).unwrap();
        let cmd_amf_low = &plan_amf_low.segment_commands[0];
        assert_eq!(value_after(cmd_amf_low, "-rc"), "vbr_peak");
        assert_eq!(value_after(cmd_amf_low, "-maxrate"), "250k");
        let bv_low: i64 = value_after(cmd_amf_low, "-b:v").trim_end_matches('k').parse().unwrap();
        assert!(bv_low <= 250, "expected -b:v <= 250k, got {}k", bv_low);

        // 3. Intel QSV (CRF mode)
        let mut p_qsv = project();
        p_qsv.output.profile_mode = "custom".into();
        p_qsv.output.match_source_bitrate = false;
        p_qsv.output.encode.rate_control = "crf".into();
        p_qsv.output.encode.video_codec = "h264_qsv".into();
        p_qsv.output.encode.crf = 28;
        let plan_qsv = build_export_plan(&p_qsv, "out.mp4", "tmp", "ffmpeg", &infos, &rates).unwrap();
        let cmd_qsv = &plan_qsv.segment_commands[0];
        assert_eq!(value_after(cmd_qsv, "-c:v"), "h264_qsv");
        assert_eq!(value_after(cmd_qsv, "-preset"), "medium");
        assert_eq!(value_after(cmd_qsv, "-global_quality"), "28");
        assert!(plan_qsv.warnings.iter().any(|w| w.contains("Intel QSV")));
    }

    #[test]
    fn hw_encoder_falls_back_to_libx264_for_non_8bit_pix_fmt() {
        for pf in ["yuv420p10le", "yuv422p", "yuv444p"] {
            let mut p = project();
            p.output.profile_mode = "custom".into();
            p.output.encode.video_codec = "h264_nvenc".into();
            let mut infos = HashMap::new();
            infos.insert("s1".into(), info_with(Some("high"), pf));
            let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new()).unwrap();
            let cmd = &plan.segment_commands[0];
            assert_eq!(value_after(cmd, "-c:v"), "libx264", "pix_fmt {pf} must stay on libx264: {cmd:?}");
            assert!(!plan.warnings.iter().any(|w| w.contains("已启用 NVIDIA NVENC")));
            assert!(plan.warnings.iter().any(|w| w.contains("已自动改用 libx264")));
        }
    }

    #[test]
    fn builtin_720p_respects_explicit_libx264_and_nvenc_aq_flag() {
        let mut p = project();
        p.output.profile_mode = "builtin_720p".into();
        p.output.encode.video_codec = "libx264".into();
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let plan = build_export_plan(&p, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new()).unwrap();
        assert_eq!(value_after(&plan.segment_commands[0], "-c:v"), "libx264");

        let mut p_nv = project();
        p_nv.output.profile_mode = "custom".into();
        p_nv.output.encode.video_codec = "h264_nvenc".into();
        let plan_no_aq = build_export_plan_with_opts(&p_nv, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new(), false).unwrap();
        assert!(!plan_no_aq.segment_commands[0].contains(&"-spatial-aq".to_string()));
        let plan_aq = build_export_plan_with_opts(&p_nv, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new(), true).unwrap();
        assert_eq!(value_after(&plan_aq.segment_commands[0], "-spatial-aq"), "1");
        assert_eq!(value_after(&plan_aq.segment_commands[0], "-temporal-aq"), "1");
        assert_eq!(value_after(&plan_aq.segment_commands[0], "-rc-lookahead"), "20");
    }

    #[test]
    fn single_segment_lossless_mkv_concat_reuses_ext() {
        let mut p = project();
        p.output.mode = ExportMode::Lossless;
        p.sources[0].path = "D:/videos/x.mkv".into();
        let infos = HashMap::new();
        let plan = build_export_plan(&p, "D:/out/clip.mkv", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new()).unwrap();
        let seg_dest = plan.segment_commands[0].last().unwrap().clone();
        assert!(seg_dest.ends_with("seg_000.mkv"), "unexpected seg dest: {seg_dest}");
        assert_eq!(value_after(&plan.concat_command, "-i"), seg_dest);
    }

    #[test]
    fn precise_full_video_zero_crop_passthrough_vs_trimmed_reencode() {
        // Full video, in_ms == 0, out_ms >= duration_ms, profile_mode == "source" -> -c copy
        let mut p_full = project();
        p_full.output.profile_mode = "source".into();
        p_full.sources[0].duration_ms = 10_000;
        p_full.clips[0].start = crate::model::Boundary::at_time(0, 0);
        p_full.clips[0].end = crate::model::Boundary::at_time(10_000, 0);
        let mut infos = HashMap::new();
        infos.insert("s1".into(), info());
        let plan_full = build_export_plan(&p_full, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new()).unwrap();
        let cmd_full = &plan_full.segment_commands[0];
        assert_eq!(value_after(cmd_full, "-c"), "copy", "full zero-crop source should use -c copy: {cmd_full:?}");
        assert!(!cmd_full.contains(&"-ss".to_string()));
        assert!(!cmd_full.contains(&"libx264".to_string()));

        // Incompatible codec for mp4 (AV1/Opus) must NOT -c copy into mp4
        let mut infos_av1 = HashMap::new();
        infos_av1.insert("s1".into(), av1_info());
        let plan_av1 = build_export_plan(&p_full, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos_av1, &HashMap::new()).unwrap();
        assert!(plan_av1.segment_commands[0].contains(&"libx264".to_string()));

        // Trimmed (in_ms > 0) MUST re-encode with libx264, never -c copy
        let mut p_trim = p_full.clone();
        p_trim.clips[0].start = crate::model::Boundary::at_time(1_000, 0);
        let plan_trim = build_export_plan(&p_trim, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new()).unwrap();
        let cmd_trim = &plan_trim.segment_commands[0];
        assert!(cmd_trim.contains(&"libx264".to_string()), "in_ms > 0 must re-encode: {cmd_trim:?}");
        assert!(!cmd_trim.contains(&"-c".to_string()) || value_after(cmd_trim, "-c:v") == "libx264");

        // Multi-segment MUST re-encode
        let mut p_multi = p_full.clone();
        let mut c2 = p_multi.clips[0].clone();
        c2.id = "c2".into();
        p_multi.clips.push(c2);
        let plan_multi = build_export_plan(&p_multi, "D:/out/clip.mp4", "D:/tmp/work", "ffmpeg", &infos, &HashMap::new()).unwrap();
        assert!(plan_multi.segment_commands[0].contains(&"libx264".to_string()));
    }
}
