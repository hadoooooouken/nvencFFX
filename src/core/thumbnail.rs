//! Frame previews above the trim slider.

use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use super::probe::hidden_command;

/// Width of the preview (`352x198` box); the height follows the video.
pub const WIDTH: usize = 352;
/// Each attempt is given up after this long.
const TIMEOUT: Duration = Duration::from_secs(2);

/// One decoded frame, RGBA.
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// The attempts in order: CUDA decode with an 8-bit download, then 10-bit, then
/// the CPU. ffmpeg converts the frame to raw RGBA, so no image decoder is needed.
/// With `keyframe`, the seek stops at the keyframe at or before `seconds` and its
/// timestamp is kept as is, so a time past the video's last frame still gives one.
pub fn commands(ffmpeg: &str, input: &str, seconds: f64, keyframe: bool) -> [Vec<String>; 3] {
    let at = format!("{seconds:.3}");
    let command = |decode: &[&str], vf: &str| {
        let mut args = vec![ffmpeg];
        args.extend(decode);
        if keyframe {
            args.push("-noaccurate_seek");
        }
        args.extend(["-ss", &at, "-i", input, "-vframes", "1", "-vf", vf, "-an"]);
        if keyframe {
            args.extend(["-fps_mode", "passthrough"]);
        }
        args.extend(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]);
        args.into_iter().map(str::to_owned).collect::<Vec<_>>()
    };
    let cuda = ["-threads", "1", "-hwaccel", "cuda", "-hwaccel_output_format", "cuda"];
    let cuda_vf = |format: &str| format!("scale_cuda={WIDTH}:-2:interp_algo=bilinear,hwdownload,format={format}");
    [command(&cuda, &cuda_vf("nv12")), command(&cuda, &cuda_vf("p010le")), command(&[], &format!("scale={WIDTH}:-1"))]
}

/// The frame at `seconds`, from the first attempt that delivers one. Stops
/// immediately when `cancel` is set. For each decoder tier, falls back to the
/// last keyframe if the exact seek timed out or decoded cleanly with no frame
/// (e.g. when audio runs past video).
pub fn grab(ffmpeg: &str, input: &str, seconds: f64, cancel: &AtomicBool) -> Option<Frame> {
    let keyframes = commands(ffmpeg, input, seconds, true);
    for (exact, keyframe) in commands(ffmpeg, input, seconds, false).into_iter().zip(keyframes) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(frame) = pick(run(&exact, cancel, TIMEOUT), cancel, || run(&keyframe, cancel, TIMEOUT)) {
            return Some(frame);
        }
    }
    None
}

enum Run {
    Frame(Frame),
    Empty,
    TimedOut,
    Failed,
}

fn pick(first: Run, cancel: &AtomicBool, fallback: impl FnOnce() -> Run) -> Option<Frame> {
    match first {
        Run::Frame(frame) => Some(frame),
        Run::Empty | Run::TimedOut if !cancel.load(Ordering::Relaxed) => match fallback() {
            Run::Frame(frame) => Some(frame),
            _ => None,
        },
        _ => None,
    }
}

fn run(args: &[String], cancel: &AtomicBool, timeout: Duration) -> Run {
    if cancel.load(Ordering::Relaxed) {
        return Run::Failed;
    }
    let mut cmd = hidden_command(Path::new(&args[0]));
    cmd.args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return Run::Failed;
    };
    let stdout = drain(child.stdout.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Run::Failed;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Run::Failed;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Run::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = stdout.join().unwrap_or_default();
    if !status.success() {
        return Run::Failed;
    }
    frame(out).map_or(Run::Empty, Run::Frame)
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

/// Whole RGBA rows of [`WIDTH`] pixels.
fn frame(rgba: Vec<u8>) -> Option<Frame> {
    let row = WIDTH * 4;
    (!rgba.is_empty() && rgba.len().is_multiple_of(row)).then(|| Frame { width: WIDTH, height: rgba.len() / row, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempts_and_frame_size() {
        let [nv12, p010, cpu] = commands("ffmpeg", "in.mkv", 12.0 + 1.0 / 3.0, false);
        assert_eq!(
            nv12.join(" "),
            "ffmpeg -threads 1 -hwaccel cuda -hwaccel_output_format cuda -ss 12.333 -i in.mkv -vframes 1 \
             -vf scale_cuda=352:-2:interp_algo=bilinear,hwdownload,format=nv12 -an -f rawvideo -pix_fmt rgba pipe:1"
        );
        assert!(p010.iter().any(|a| a.ends_with("format=p010le")));
        assert_eq!(cpu.join(" "), "ffmpeg -ss 12.333 -i in.mkv -vframes 1 -vf scale=352:-1 -an -f rawvideo -pix_fmt rgba pipe:1");

        let [nv12, ..] = commands("ffmpeg", "in.mkv", 12.0, true);
        assert_eq!(
            nv12.join(" "),
            "ffmpeg -threads 1 -hwaccel cuda -hwaccel_output_format cuda -noaccurate_seek -ss 12.000 -i in.mkv \
             -vframes 1 -vf scale_cuda=352:-2:interp_algo=bilinear,hwdownload,format=nv12 -an -fps_mode passthrough \
             -f rawvideo -pix_fmt rgba pipe:1"
        );

        let f = frame(vec![0; WIDTH * 4 * 198]).unwrap();
        assert_eq!((f.width, f.height), (352, 198));
        assert!(frame(vec![0; WIDTH * 4 + 3]).is_none());
        assert!(frame(Vec::new()).is_none());
    }

    #[test]
    fn fallback_runs_only_on_empty_or_timeout() {
        let make = || Frame { width: WIDTH, height: 1, rgba: vec![0; WIDTH * 4] };
        let cancel = AtomicBool::new(false);

        let mut called = false;
        assert!(pick(Run::Frame(make()), &cancel, || { called = true; Run::Empty }).is_some());
        assert!(!called);

        for first in [Run::Empty, Run::TimedOut] {
            let mut called = false;
            let got = pick(first, &cancel, || { called = true; Run::Frame(make()) });
            assert!(called && got.is_some());
        }

        let mut called = false;
        assert!(pick(Run::Failed, &cancel, || { called = true; Run::Frame(make()) }).is_none());
        assert!(!called);

        let cancelled = AtomicBool::new(true);
        let mut called = false;
        assert!(pick(Run::Empty, &cancelled, || { called = true; Run::Frame(make()) }).is_none());
        assert!(!called);
        let mut called = false;
        assert!(pick(Run::TimedOut, &cancelled, || { called = true; Run::Frame(make()) }).is_none());
        assert!(!called);
    }

    #[cfg(windows)]
    #[test]
    fn cancel_and_timeout_stop_running_process() {
        use std::sync::Arc;
        let args = ["ping", "-n", "30", "127.0.0.1"].map(str::to_owned).to_vec();

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            flag.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        assert!(matches!(run(&args, &cancel, TIMEOUT), Run::Failed));
        killer.join().unwrap();
        assert!(started.elapsed() < TIMEOUT);

        let no_cancel = AtomicBool::new(false);
        let started = Instant::now();
        assert!(matches!(run(&args, &no_cancel, Duration::from_millis(80)), Run::TimedOut));
        assert!(started.elapsed() < TIMEOUT);
    }

    /// A 4:3 test clip whose audio runs a second past the video: a frame comes back
    /// (from CUDA or the CPU), also past the video's end, and ffprobe reads the
    /// clip's size. Skipped without ffmpeg / ffprobe on `PATH`.
    #[test]
    fn frames_and_sizes_from_a_real_clip() {
        use crate::core::probe;
        let (Some(ffmpeg), Some(ffprobe)) = (probe::find_executable("ffmpeg.exe"), probe::find_executable("ffprobe.exe"))
        else {
            return;
        };
        let clip = std::env::temp_dir().join(format!("nvencffx-thumb-{}.mp4", std::process::id()));
        let made = hidden_command(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=3:size=640x480:rate=25"])
            .args(["-f", "lavfi", "-i", "sine=duration=4", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(made.success());
        let clip_str = clip.to_string_lossy();
        let cancel = AtomicBool::new(false);
        assert_eq!(probe::resolution(&ffprobe, &clip_str), Some((640, 480)));
        for seconds in [1.5, 3.9] {
            let f = grab(&ffmpeg.to_string_lossy(), &clip_str, seconds, &cancel).expect("a frame");
            assert_eq!((f.width, f.height), (352, 264));
            assert_eq!(f.rgba.len(), 352 * 264 * 4);
        }
        assert!(grab(&ffmpeg.to_string_lossy(), r"Z:\missing.mp4", 1.0, &cancel).is_none());
        let cancelled = AtomicBool::new(true);
        assert!(grab(&ffmpeg.to_string_lossy(), &clip_str, 1.5, &cancelled).is_none());
        let _ = std::fs::remove_file(clip);
    }
}
