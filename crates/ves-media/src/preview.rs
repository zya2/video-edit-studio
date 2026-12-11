//! Streaming preview engine.
//!
//! Playback used to spawn one ffmpeg process per displayed frame,
//! which capped playback at a few fps and (on Windows) flashed a
//! console window for every spawn. This module instead runs one
//! long-lived ffmpeg per stream:
//!
//! * video: the timeline composite (same graph shape as export) is
//!   rendered to raw RGBA frames on a pipe. A reader thread forwards
//!   `(pts, frame)` pairs through a small bounded channel, so pipe
//!   backpressure keeps ffmpeg from racing far ahead of playback.
//! * audio: the timeline mix is rendered to s16le PCM on a pipe and
//!   buffered in a ring buffer that the audio device callback drains.
//!   Consumed samples double as the playback clock, which keeps audio
//!   and video in sync by construction.
//!
//! Seeking is a restart: kill the processes, start new ones at the
//! new `t0` (each input gets an input-side `-ss` fast seek).

use crate::frame::Frame;
use crate::tools::FfmpegTools;
use crate::MediaError;
use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use ves_core::{MediaId, MediaKind, Project, TrackKind};

/// Formats a number for the filter graph without float noise.
fn num(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// Preview resolution relative to the project size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewScale {
    Full,
    Half,
    Quarter,
}

impl PreviewScale {
    pub fn factor(&self) -> f64 {
        match self {
            PreviewScale::Full => 1.0,
            PreviewScale::Half => 0.5,
            PreviewScale::Quarter => 0.25,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            PreviewScale::Full => "フル",
            PreviewScale::Half => "1/2",
            PreviewScale::Quarter => "1/4",
        }
    }
}

fn scaled_size(project: &Project, scale: PreviewScale) -> (u32, u32) {
    let f = scale.factor();
    let even = |v: u32| (((v as f64 * f) as u32) & !1).max(2);
    (even(project.width), even(project.height))
}

fn preview_fps(project: &Project) -> f64 {
    project.fps.clamp(1.0, 60.0)
}

/// One ffmpeg input for the preview graph: a media file seeked to the
/// source offset that corresponds to the preview start time.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewInput {
    pub media_id: MediaId,
    pub path: PathBuf,
    /// Input-side `-ss` seek (seconds into the source). Ignored for
    /// images, which are looped instead.
    pub seek: f64,
    pub loop_image: bool,
    /// Set for the synthetic lavfi fallback input used when no clip is
    /// active after `t0`.
    pub lavfi: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreviewVideoPlan {
    pub inputs: Vec<PreviewInput>,
    pub filter_complex: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Timeline time the stream starts at.
    pub t0: f64,
    /// Seconds of timeline covered (`project.duration() - t0`).
    pub duration: f64,
}

#[derive(Debug, Clone)]
pub struct PreviewAudioPlan {
    pub inputs: Vec<PreviewInput>,
    pub filter_complex: String,
    pub sample_rate: u32,
    pub t0: f64,
    pub duration: f64,
}

struct ClipWindow {
    /// Source offset to seek to (the source time at `max(start, t0)`).
    seek: f64,
    /// Start relative to `t0`.
    rel_start: f64,
    /// Remaining clip length from `max(start, t0)`.
    remaining: f64,
}

fn clip_window(clip: &ves_core::Clip, t0: f64) -> Option<ClipWindow> {
    let eff_start = clip.timeline_start.max(t0);
    let remaining = clip.timeline_end() - eff_start;
    if remaining <= 1e-9 {
        return None;
    }
    Some(ClipWindow {
        seek: clip.source_in + (eff_start - clip.timeline_start),
        rel_start: eff_start - t0,
        remaining,
    })
}

/// Builds the preview video graph. Pure (no process execution) so the
/// graph can be unit-tested.
pub fn build_preview_video_plan(
    project: &Project,
    t0: f64,
    scale: PreviewScale,
) -> Result<PreviewVideoPlan, MediaError> {
    let total = project.duration();
    if total <= 0.0 {
        return Err(MediaError::EmptyProject);
    }
    let t0 = t0.clamp(0.0, total);
    let duration = (total - t0).max(0.0);
    let (w, h) = scaled_size(project, scale);
    let fps = preview_fps(project);

    let mut inputs: Vec<PreviewInput> = Vec::new();
    let mut filters: Vec<String> = Vec::new();
    filters.push(format!(
        "color=c=black:s={w}x{h}:r={}:d={}[base]",
        num(fps),
        num(duration)
    ));

    let mut overlay_prev = "base".to_string();
    let mut video_count = 0usize;
    for track in &project.tracks {
        if track.kind != TrackKind::Video || track.hidden {
            continue;
        }
        for clip in &track.clips {
            let Some(win) = clip_window(clip, t0) else {
                continue;
            };
            let media = project
                .media(clip.media_id)
                .ok_or(MediaError::EmptyProject)?;
            let idx = inputs.len();
            inputs.push(PreviewInput {
                media_id: clip.media_id,
                path: PathBuf::from(&media.path),
                seek: win.seek,
                loop_image: media.kind == MediaKind::Image,
                lavfi: None,
            });
            let label = format!("v{video_count}");
            let opacity = if clip.opacity < 1.0 {
                format!(",colorchannelmixer=aa={}", num(clip.opacity))
            } else {
                String::new()
            };
            filters.push(format!(
                "[{idx}:v]trim=start=0:end={},setpts=PTS-STARTPTS+{}/TB,fps={},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=yuva420p{opacity}[{label}]",
                num(win.remaining),
                num(win.rel_start),
                num(fps),
            ));
            let out_label = format!("ov{video_count}");
            filters.push(format!(
                "[{overlay_prev}][{label}]overlay=0:0:enable='between(t,{},{})':eof_action=pass[{out_label}]",
                num(win.rel_start),
                num(win.rel_start + win.remaining),
            ));
            overlay_prev = out_label;
            video_count += 1;
        }
    }

    if inputs.is_empty() {
        // ffmpeg needs at least one input; feed it the black base as a
        // lavfi source and skip the filter-side base.
        inputs.push(PreviewInput {
            media_id: MediaId(0),
            path: PathBuf::new(),
            seek: 0.0,
            loop_image: false,
            lavfi: Some(format!(
                "color=c=black:s={w}x{h}:r={}:d={}",
                num(fps),
                num(duration)
            )),
        });
        filters.clear();
        filters.push("[0:v]format=rgba[vout]".to_string());
    } else {
        filters.push(format!("[{overlay_prev}]format=rgba[vout]"));
    }

    Ok(PreviewVideoPlan {
        inputs,
        filter_complex: filters.join(";"),
        width: w,
        height: h,
        fps,
        t0,
        duration,
    })
}

struct AudioWindow {
    input: usize,
    rel_start: f64,
    remaining: f64,
    volume: f64,
}

/// Builds the preview audio graph (stereo s16le at `sample_rate`).
/// Pure (no process execution).
pub fn build_preview_audio_plan(
    project: &Project,
    t0: f64,
    sample_rate: u32,
) -> Result<PreviewAudioPlan, MediaError> {
    let total = project.duration();
    if total <= 0.0 {
        return Err(MediaError::EmptyProject);
    }
    let t0 = t0.clamp(0.0, total);
    let duration = (total - t0).max(0.0);

    let mut inputs: Vec<PreviewInput> = Vec::new();
    let mut contribs: Vec<AudioWindow> = Vec::new();
    for track in &project.tracks {
        if track.muted {
            continue;
        }
        if track.kind == TrackKind::Video && track.hidden {
            continue;
        }
        for clip in &track.clips {
            let Some(media) = project.media(clip.media_id) else {
                continue;
            };
            if !media.has_audio {
                continue;
            }
            let Some(win) = clip_window(clip, t0) else {
                continue;
            };
            let idx = inputs.len();
            inputs.push(PreviewInput {
                media_id: clip.media_id,
                path: PathBuf::from(&media.path),
                seek: win.seek,
                loop_image: false,
                lavfi: None,
            });
            contribs.push(AudioWindow {
                input: idx,
                rel_start: win.rel_start,
                remaining: win.remaining,
                volume: clip.volume,
            });
        }
    }

    let filter_complex = if contribs.is_empty() {
        inputs.push(PreviewInput {
            media_id: MediaId(0),
            path: PathBuf::new(),
            seek: 0.0,
            loop_image: false,
            lavfi: Some(format!(
                "anullsrc=channel_layout=stereo:sample_rate={sample_rate}"
            )),
        });
        format!("[0:a]atrim=end={}[aout]", num(duration))
    } else {
        let mut filters: Vec<String> = Vec::new();
        let mut labels = Vec::new();
        for (i, a) in contribs.iter().enumerate() {
            let label = format!("a{i}");
            filters.push(format!(
                "[{}:a]atrim=start=0:end={},asetpts=PTS-STARTPTS,aresample={},volume={},adelay={}:all=1[{label}]",
                a.input,
                num(a.remaining),
                sample_rate,
                num(a.volume),
                (a.rel_start * 1000.0).round() as u64,
            ));
            labels.push(format!("[{label}]"));
        }
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:normalize=0,apad,atrim=end={}[aout]",
            labels.join(""),
            contribs.len(),
            num(duration)
        ));
        filters.join(";")
    };

    Ok(PreviewAudioPlan {
        inputs,
        filter_complex,
        sample_rate,
        t0,
        duration,
    })
}

fn add_inputs(cmd: &mut std::process::Command, inputs: &[PreviewInput]) {
    for input in inputs {
        if let Some(lavfi) = &input.lavfi {
            cmd.args(["-f", "lavfi", "-i", lavfi]);
            continue;
        }
        if input.loop_image {
            cmd.args(["-loop", "1"]);
        } else if input.seek > 0.001 {
            cmd.args(["-ss", &num(input.seek)]);
        }
        cmd.arg("-i").arg(&input.path);
    }
}

fn spawn_stderr_drain(child: &mut Child) -> Arc<Mutex<String>> {
    let tail = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let tail = Arc::clone(&tail);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let mut guard = tail.lock().unwrap();
                        guard.push_str(&text);
                        if guard.len() > 8192 {
                            let cut = guard.len() - 8192;
                            guard.drain(..cut);
                        }
                    }
                }
            }
        });
    }
    tail
}

/// Streaming video preview: one ffmpeg process compositing the
/// timeline from `t0`, frames delivered over a bounded channel.
pub struct PreviewEngine {
    child: Child,
    rx: Option<Receiver<(f64, Vec<u8>)>>,
    reader: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<String>>,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub t0: f64,
    pub duration: f64,
    current: Option<Frame>,
    current_pts: f64,
    pending: Option<(f64, Vec<u8>)>,
    ended: bool,
}

impl PreviewEngine {
    pub fn start(
        tools: &FfmpegTools,
        project: &Project,
        t0: f64,
        scale: PreviewScale,
    ) -> Result<PreviewEngine, MediaError> {
        let plan = build_preview_video_plan(project, t0, scale)?;
        let mut cmd = tools.ffmpeg_command();
        cmd.args(["-v", "error", "-nostdin"]);
        add_inputs(&mut cmd, &plan.inputs);
        cmd.arg("-filter_complex")
            .arg(&plan.filter_complex)
            .args(["-map", "[vout]"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba"])
            .args(["-r", &num(plan.fps)])
            .args(["-t", &num(plan.duration)])
            .arg("pipe:1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| MediaError::Io(e.to_string()))?;
        let stderr_tail = spawn_stderr_drain(&mut child);
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| MediaError::Io("ffmpegのstdoutを開けませんでした".into()))?;

        let frame_bytes = (plan.width * plan.height * 4) as usize;
        let (tx, rx): (SyncSender<(f64, Vec<u8>)>, Receiver<(f64, Vec<u8>)>) =
            sync_channel(3);
        let (fps, start_t0) = (plan.fps, plan.t0);
        let reader = std::thread::spawn(move || {
            let mut index: u64 = 0;
            loop {
                let mut buf = vec![0u8; frame_bytes];
                if stdout.read_exact(&mut buf).is_err() {
                    break;
                }
                let pts = start_t0 + index as f64 / fps;
                index += 1;
                if tx.send((pts, buf)).is_err() {
                    break;
                }
            }
        });

        Ok(PreviewEngine {
            child,
            rx: Some(rx),
            reader: Some(reader),
            stderr_tail,
            width: plan.width,
            height: plan.height,
            fps: plan.fps,
            t0: plan.t0,
            duration: plan.duration,
            current: None,
            current_pts: f64::NEG_INFINITY,
            pending: None,
            ended: false,
        })
    }

    /// Advances the stream to timeline time `t` and returns the newest
    /// frame with `pts <= t` (older frames are discarded). Returns
    /// `None` until the first frame arrives.
    pub fn poll(&mut self, t: f64) -> Option<&Frame> {
        loop {
            if self.pending.is_none() {
                match self.rx.as_ref().map(|rx| rx.try_recv()) {
                    Some(Ok(frame)) => self.pending = Some(frame),
                    Some(Err(TryRecvError::Empty)) => break,
                    _ => {
                        self.ended = true;
                        break;
                    }
                }
            }
            let (pts, _) = self.pending.as_ref().unwrap();
            if *pts <= t + 1e-9 {
                let (pts, rgba) = self.pending.take().unwrap();
                self.current = Some(Frame {
                    width: self.width,
                    height: self.height,
                    rgba,
                });
                self.current_pts = pts;
            } else {
                break;
            }
        }
        self.current.as_ref()
    }

    /// Presentation timestamp of the frame `poll` last returned.
    pub fn current_pts(&self) -> f64 {
        self.current_pts
    }

    /// True once ffmpeg has finished and every frame was delivered.
    pub fn ended(&self) -> bool {
        self.ended && self.pending.is_none()
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        // Drop the receiver first so a reader blocked on a full
        // channel wakes up, then kill ffmpeg.
        self.rx = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for PreviewEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Shared audio ring buffer between the ffmpeg reader thread and the
/// audio device callback. The callback side only touches this type,
/// so the GUI crate can hand an `Arc<AudioShared>` to cpal.
pub struct AudioShared {
    ring: Mutex<VecDeque<i16>>,
    consumed_frames: AtomicU64,
    gate_open: AtomicBool,
    finished: AtomicBool,
    pub sample_rate: u32,
    /// Ring capacity in interleaved samples (2 s of stereo).
    capacity_samples: usize,
}

impl AudioShared {
    fn new(sample_rate: u32) -> Self {
        AudioShared {
            ring: Mutex::new(VecDeque::new()),
            consumed_frames: AtomicU64::new(0),
            gate_open: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            sample_rate,
            capacity_samples: sample_rate as usize * 2 * 2,
        }
    }

    fn push(&self, samples: &[i16]) {
        let mut ring = self.ring.lock().unwrap();
        ring.extend(samples.iter().copied());
    }

    fn buffered_frames(&self) -> usize {
        self.ring.lock().unwrap().len() / 2
    }

    pub fn buffered_seconds(&self) -> f64 {
        self.buffered_frames() as f64 / self.sample_rate as f64
    }

    /// Seconds of audio the device has consumed since the gate opened.
    /// This is the playback clock offset from the stream's `t0`.
    pub fn played_seconds(&self) -> f64 {
        self.consumed_frames.load(Ordering::Relaxed) as f64 / self.sample_rate as f64
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }

    /// Fills `out` (interleaved, `channels` per frame) from the ring.
    /// Before the gate opens (first ~0.25 s buffered) this outputs
    /// silence without advancing the clock, so playback starts with
    /// audio and video aligned. After the gate opens, underruns are
    /// padded with silence and still advance the clock.
    pub fn fill_i16(&self, out: &mut [i16], channels: usize) {
        if channels == 0 {
            return;
        }
        if !self.gate_open.load(Ordering::Relaxed) {
            if self.buffered_frames() >= (self.sample_rate / 4) as usize
                || self.is_finished()
            {
                self.gate_open.store(true, Ordering::Relaxed);
            } else {
                out.fill(0);
                return;
            }
        }
        let frames = out.len() / channels;
        let mut ring = self.ring.lock().unwrap();
        for f in 0..frames {
            let left = ring.pop_front().unwrap_or(0);
            let right = ring.pop_front().unwrap_or(left);
            match channels {
                1 => out[f] = ((left as i32 + right as i32) / 2) as i16,
                2 => {
                    out[f * 2] = left;
                    out[f * 2 + 1] = right;
                }
                _ => {
                    out[f * channels] = left;
                    out[f * channels + 1] = right;
                    for c in 2..channels {
                        out[f * channels + c] = 0;
                    }
                }
            }
        }
        drop(ring);
        self.consumed_frames
            .fetch_add(frames as u64, Ordering::Relaxed);
    }

    pub fn fill_f32(&self, out: &mut [f32], channels: usize) {
        if channels == 0 {
            return;
        }
        // Convert through a small stack buffer to reuse fill_i16.
        let mut buf = [0i16; 4096];
        let mut offset = 0;
        while offset < out.len() {
            let n = (out.len() - offset).min(buf.len());
            // Keep chunks frame-aligned.
            let n = n - (n % channels);
            if n == 0 {
                break;
            }
            self.fill_i16(&mut buf[..n], channels);
            for (dst, src) in out[offset..offset + n].iter_mut().zip(buf[..n].iter()) {
                *dst = *src as f32 / 32768.0;
            }
            offset += n;
        }
    }
}

/// Streaming preview audio: one ffmpeg process rendering the timeline
/// mix to s16le PCM, buffered for the audio device callback.
pub struct PreviewAudio {
    child: Child,
    reader: Option<JoinHandle<()>>,
    shared: Arc<AudioShared>,
    stderr_tail: Arc<Mutex<String>>,
    pub t0: f64,
    pub duration: f64,
}

impl PreviewAudio {
    pub fn start(
        tools: &FfmpegTools,
        project: &Project,
        t0: f64,
        sample_rate: u32,
    ) -> Result<PreviewAudio, MediaError> {
        let plan = build_preview_audio_plan(project, t0, sample_rate)?;
        let mut cmd = tools.ffmpeg_command();
        cmd.args(["-v", "error", "-nostdin"]);
        add_inputs(&mut cmd, &plan.inputs);
        cmd.arg("-filter_complex")
            .arg(&plan.filter_complex)
            .args(["-map", "[aout]"])
            .args(["-f", "s16le", "-ac", "2"])
            .args(["-ar", &sample_rate.to_string()])
            .args(["-t", &num(plan.duration)])
            .arg("pipe:1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| MediaError::Io(e.to_string()))?;
        let stderr_tail = spawn_stderr_drain(&mut child);
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| MediaError::Io("ffmpegのstdoutを開けませんでした".into()))?;

        let shared = Arc::new(AudioShared::new(sample_rate));
        let reader_shared = Arc::clone(&shared);
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            let mut carry: Option<u8> = None;
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut bytes: Vec<u8> = Vec::with_capacity(n + 1);
                        if let Some(c) = carry.take() {
                            bytes.push(c);
                        }
                        bytes.extend_from_slice(&buf[..n]);
                        let usable = bytes.len() - (bytes.len() % 2);
                        if usable < bytes.len() {
                            carry = Some(bytes[usable]);
                        }
                        let samples: Vec<i16> = bytes[..usable]
                            .chunks_exact(2)
                            .map(|c| i16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        // Backpressure: wait while the ring is full.
                        loop {
                            let len = reader_shared.ring.lock().unwrap().len();
                            if len < reader_shared.capacity_samples
                                || reader_shared.finished.load(Ordering::Relaxed)
                            {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        reader_shared.push(&samples);
                    }
                }
            }
            reader_shared.finished.store(true, Ordering::Relaxed);
        });

        Ok(PreviewAudio {
            child,
            reader: Some(reader),
            shared,
            stderr_tail,
            t0: plan.t0,
            duration: plan.duration,
        })
    }

    /// Handle for the audio device callback.
    pub fn shared(&self) -> Arc<AudioShared> {
        Arc::clone(&self.shared)
    }

    /// Current timeline position according to consumed audio samples.
    pub fn position_seconds(&self) -> f64 {
        self.t0 + self.shared.played_seconds()
    }

    pub fn buffered_seconds(&self) -> f64 {
        self.shared.buffered_seconds()
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        self.shared.finished.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for PreviewAudio {
    fn drop(&mut self) {
        self.stop();
    }
}
