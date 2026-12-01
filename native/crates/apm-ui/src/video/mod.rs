//! Background video (1.x `BackgroundVideo.tsx` + the `appmedia://` protocol).
//!
//! A platform decoder runs on its own thread and hands finished BGRA frames to the window as
//! `RenderImage`s, which GPUI uploads to its sprite atlas and draws under the UI.
//!
//! Cost is kept down by doing as little per frame as possible:
//! - frames are produced at (about) the size they are drawn, never larger than the video, and at
//!   most `MAX_FRAME` a side (see `mf.rs`: the decoder's NV12 scaled on the CPU, by `apm-pixels`);
//! - behind the app (scope "app") the video is blurred, so it is decoded much smaller than the
//!   window and blurred on the CPU at that size, which is cheap; GPUI's linear sampling scales it up;
//! - at most 30 frames a second are shown (fewer if the video has fewer), paced by timestamp;
//! - nothing is decoded while the window is hidden or minimized, or while the video is not on
//!   screen, and the decoder is released when the window closes (the entity is dropped with it);
//! - a video larger than 720p is played from a ≤720p copy made once in the background
//!   ([`proxy_path`]); the original's first frame is shown as a still until the copy is ready.
//!
//! Playback loops on end of stream rather than at the duration in the file header, so a fragmented
//! MP4 whose header declares a shorter duration plays to the end (a 1.x bug).
//!
//! GPUI has no way to update an atlas texture in place: each frame is a new `RenderImage`, and the
//! previous one is released from the atlas when the next arrives (`Window::drop_image`). At the
//! sizes used here that upload is small, and the frame shares the atlas texture with the UI's other
//! images instead of needing a texture of its own. The pixel buffer cannot be reused either
//! (`RenderImage` owns it and gives no way back), so each frame is one allocation.
//!
//! The UI over the video ("glass") is drawn by the shell and the views through
//! `AppModel::surface_palette` and `Palette::glass_tint`.

// The frame pipeline helpers are used by the Windows decoder; other platforms have a stub for now.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use futures::StreamExt as _;
use gpui::{div, img, prelude::*, Context, ObjectFit, RenderImage, Task, Window};

#[cfg(windows)]
mod mf;

// The per-frame pixel loops live in `apm-pixels` so they can be built at opt-level 3.
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use apm_pixels::{blur_bgra, mean_luminance, nv12_scale, nv12_to_bgra, Nv12};

/// 1.x `DEFAULT_BACKGROUND_BLUR` / `MIN_` / `MAX_`: low enough that the video still visibly
/// moves, high enough that text stays comfortable.
pub const DEFAULT_BLUR: f32 = 12.0;
pub const MIN_BLUR: f32 = 0.0;
pub const MAX_BLUR: f32 = 40.0;

/// Largest decoded frame side, in pixels (see [`Params::output_size`]).
pub const MAX_FRAME: u32 = 1024;

/// Where the smaller copies of large videos are kept, under the app-data directory. 2.0's alone:
/// settings keep pointing at the original, so 1.x (and a cleared cache) still play it.
pub const CACHE_DIR: &str = "background-cache";

/// Videos with more pixels a frame than this (720p, with room for padded rows) play from a copy.
const PROXY_ABOVE_PIXELS: u64 = 1280 * 736;

/// The copy's pixels per frame: 720p's.
const PROXY_PIXELS: f64 = 1280.0 * 720.0;

/// Whether a `w` × `h` video plays from a smaller copy.
pub(crate) fn needs_proxy(w: u32, h: u32) -> bool {
    u64::from(w) * u64::from(h) > PROXY_ABOVE_PIXELS
}

/// The copy's frame size for a `w` × `h` video: 720p's pixel count (so a portrait video keeps its
/// height), same aspect, even dimensions, never larger than the video.
pub(crate) fn proxy_size(w: u32, h: u32) -> (u32, u32) {
    let s = (PROXY_PIXELS / (f64::from(w.max(1)) * f64::from(h.max(1)))).sqrt().min(1.0);
    let even = |v: f64| ((v.floor() as u32) & !1).max(2);
    (even(f64::from(w) * s), even(f64::from(h) * s))
}

/// Where the copy of `source` lives. The name carries the source's size and modification time, so
/// a changed file gets a new copy; `None` when the source cannot be read.
pub(crate) fn proxy_path(source: &Path, cache_dir: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(source).ok()?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let stem: String =
        source.file_stem()?.to_string_lossy().chars().take(64).map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    Some(cache_dir.join(format!("{stem}-{}-{modified}.mp4", meta.len())))
}

/// Delete every copy (the video was removed, or a new copy is about to be made). Best effort: a
/// file still open by a closing decoder is left for next time.
pub fn forget_cache(cache_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What to play and how. Sizes are in logical pixels of the area the video covers.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoRequest {
    pub path: PathBuf,
    /// Where a smaller copy of a large video is kept ([`CACHE_DIR`] under app data).
    pub cache_dir: PathBuf,
    pub width: f32,
    pub height: f32,
    /// Blur radius in logical pixels (CSS `blur()`, i.e. a Gaussian standard deviation). 0 = sharp.
    pub blur: f32,
}

/// Output settings the decoder reads before each frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Params {
    /// Cover-fit target in pixels; the decoder never scales above the video's own size.
    pub width: u32,
    pub height: u32,
    pub blur: f32,
}

impl Params {
    /// How much smaller than the target the video is decoded when it is blurred. A blur of σ px
    /// removes detail finer than ~σ, so decoding at 1/(σ/2) loses nothing visible and leaves a
    /// small blur (σ ≈ 2 px) to do at that size: enough that GPUI's bilinear upscale shows no
    /// blocks.
    pub fn downscale(&self) -> f32 {
        (self.blur / 2.0).floor().clamp(1.0, 20.0)
    }

    /// The decoded frame size for a `vw` × `vh` video: cover the target, divided by the blur
    /// downscale, never larger than the video, even dimensions.
    pub fn output_size(&self, vw: u32, vh: u32) -> (u32, u32) {
        let cover = (self.width as f32 / vw as f32).max(self.height as f32 / vh as f32);
        // At most MAX_FRAME on either side: a frame that size shares GPUI's 1024² sprite atlas
        // texture with the UI's other images, so each new frame reuses atlas space instead of
        // creating (and destroying) a dedicated texture.
        let fit = (MAX_FRAME as f32 / vw as f32).min(MAX_FRAME as f32 / vh as f32);
        let s = (cover / self.downscale()).min(1.0).min(fit);
        let even = |v: f32| ((v.round() as u32) & !1).max(2);
        (even(vw as f32 * s), even(vh as f32 * s))
    }

    /// σ left to apply on the decoded frame, in its own pixels.
    pub fn residual_sigma(&self) -> f32 {
        if self.blur <= 0.0 {
            0.0
        } else {
            self.blur / self.downscale()
        }
    }
}

/// UI ↔ decoder thread.
pub(crate) struct Control {
    state: Mutex<State>,
    cv: Condvar,
}

#[derive(Clone, Copy)]
struct State {
    paused: bool,
    stop: bool,
    params: Params,
    /// Bumped when `params` changes, so the decoder reconfigures once.
    generation: u64,
}

pub(crate) enum Wake {
    Stop,
    /// Resumed after this long paused.
    Run {
        paused_for: Duration,
        params: Params,
        generation: u64,
    },
}

impl Control {
    fn new(params: Params, paused: bool) -> Self {
        Control { state: Mutex::new(State { paused, stop: false, params, generation: 0 }), cv: Condvar::new() }
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        let mut s = self.state.lock().unwrap();
        f(&mut s);
        self.cv.notify_all();
    }

    /// Decoder: block while paused; report how long, and the current params.
    pub fn wait_runnable(&self) -> Wake {
        let mut s = self.state.lock().unwrap();
        let started = Instant::now();
        while s.paused && !s.stop {
            s = self.cv.wait(s).unwrap();
        }
        if s.stop {
            return Wake::Stop;
        }
        Wake::Run { paused_for: started.elapsed(), params: s.params, generation: s.generation }
    }

    /// Decoder: sleep until `due`, returning early when anything changes (stop, pause, params).
    pub fn sleep_until(&self, due: Instant, generation: u64) {
        let mut s = self.state.lock().unwrap();
        loop {
            if s.stop || s.paused || s.generation != generation {
                return;
            }
            let now = Instant::now();
            if now >= due {
                return;
            }
            s = self.cv.wait_timeout(s, due - now).unwrap().0;
        }
    }

    pub fn stopped(&self) -> bool {
        self.state.lock().unwrap().stop
    }

    /// The current output settings, without waiting.
    pub fn params(&self) -> Params {
        self.state.lock().unwrap().params
    }
}

pub(crate) enum Msg {
    /// A frame and its mean relative luminance (0–1, linear light), for the overlay tint.
    Frame(Arc<RenderImage>, f32),
    /// The file could not be opened or decoded; it is not retried until it changes.
    Failed(String),
    /// A smaller copy of a large video is being made (true) or is done (false).
    Preparing(bool),
}

/// Wrap decoded BGRA pixels (alpha already 255) for GPUI. `RenderImage` stores BGRA, so the
/// bytes go in unchanged.
pub(crate) fn render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buf = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buf)])))
}

/// Start decoding on a new thread. Frames and failures arrive on the returned channel.
fn spawn_decoder(path: &Path, cache_dir: &Path, ctl: Arc<Control>) -> mpsc::Receiver<Msg> {
    let (tx, rx) = mpsc::channel(1);
    #[cfg(windows)]
    {
        let (path, cache_dir) = (path.to_path_buf(), cache_dir.to_path_buf());
        let _ = std::thread::Builder::new().name("background-video".into()).spawn(move || mf::run(path, cache_dir, ctl, tx));
    }
    #[cfg(not(windows))]
    {
        // macOS (AVFoundation) comes with the Mac pass; until then the plain background is used.
        let _ = (path, cache_dir, ctl);
        let mut tx = tx;
        let _ = tx.try_send(Msg::Failed("Background video is not supported on this platform yet.".into()));
    }
    rx
}

struct Player {
    path: PathBuf,
    ctl: Arc<Control>,
    _task: Task<()>,
}

impl Drop for Player {
    fn drop(&mut self) {
        // The thread notices, releases the reader (and its D3D device) and exits.
        self.ctl.update(|s| s.stop = true);
    }
}

/// The video layer of the main window. Owned by the shell; dropped (decoder and all) with it.
pub struct BackgroundVideo {
    player: Option<Player>,
    current: Option<Arc<RenderImage>>,
    /// A file that failed to play (1.x `markVideoUnavailable`): treated as no video until the
    /// setting points somewhere else.
    failed: Option<PathBuf>,
    frames: u64,
    luminance: Option<f32>,
    debug_mark: Option<Instant>,
    /// A smaller copy is being made (a still frame is shown meanwhile).
    preparing: bool,
}

impl Default for BackgroundVideo {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundVideo {
    pub fn new() -> Self {
        BackgroundVideo { player: None, current: None, failed: None, frames: 0, luminance: None, debug_mark: None, preparing: false }
    }

    /// A smaller copy of the video is being made; it starts moving when that is done.
    pub fn preparing(&self) -> bool {
        self.preparing
    }

    /// The frame on screen now.
    pub fn frame(&self) -> Option<Arc<RenderImage>> {
        self.current.clone()
    }

    /// Mean relative luminance of the recent frames (0 = black, 1 = white), once one is shown.
    pub fn luminance(&self) -> Option<f32> {
        self.current.as_ref().and(self.luminance)
    }

    /// Bring playback in line with what the window wants: `None` stops and releases the decoder;
    /// `visible: false` pauses it (the decoder stays open, so it resumes at once).
    pub fn sync(&mut self, want: Option<VideoRequest>, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        let want = want.filter(|w| self.failed.as_deref() != Some(w.path.as_path()));
        let Some(want) = want else {
            if self.player.take().is_some() || self.current.is_some() {
                self.clear(window);
                cx.notify();
            }
            return;
        };
        let params = Params { width: (want.width.max(1.0)).round() as u32, height: (want.height.max(1.0)).round() as u32, blur: want.blur.max(0.0) };
        if self.player.as_ref().map(|p| p.path != want.path).unwrap_or(true) {
            self.player = None;
            self.clear(window);
            let ctl = Arc::new(Control::new(params, !visible));
            let mut rx = spawn_decoder(&want.path, &want.cache_dir, ctl.clone());
            let path = want.path.clone();
            let task = cx.spawn_in(window, async move |this, cx| {
                while let Some(msg) = rx.next().await {
                    let alive = this.update_in(cx, |this, window, cx| match msg {
                        Msg::Frame(image, luma) => this.present(image, luma, window, cx),
                        Msg::Failed(e) => {
                            eprintln!("background video: {e}");
                            this.failed = Some(path.clone());
                            this.player = None;
                            this.clear(window);
                            cx.notify();
                        }
                        Msg::Preparing(on) => {
                            this.preparing = on;
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            });
            self.player = Some(Player { path: want.path, ctl, _task: task });
            return;
        }
        if let Some(p) = &self.player {
            p.ctl.update(|s| {
                s.paused = !visible;
                // Resizes arrive per pixel while dragging; reconfigure only on a real change
                // (more than 1/8 either way) so a drag does not rebuild the pipeline each frame.
                let resize = |a: u32, b: u32| (a as f32 - b as f32).abs() > b as f32 / 8.0;
                if resize(params.width, s.params.width) || resize(params.height, s.params.height) || params.blur != s.params.blur {
                    s.params = params;
                    s.generation += 1;
                }
            });
        }
    }

    /// Pause or resume without a redraw (the window may be hidden and not drawing).
    pub fn set_paused(&mut self, paused: bool) {
        if let Some(p) = &self.player {
            p.ctl.update(|s| s.paused = paused);
        }
    }

    fn present(&mut self, image: Arc<RenderImage>, luma: f32, window: &mut Window, cx: &mut Context<Self>) {
        if self.player.is_none() {
            return;
        }
        // Smoothed, so the tint follows scene changes without flickering frame to frame.
        self.luminance = Some(match self.luminance {
            Some(l) => l + (luma - l) * 0.1,
            None => luma,
        });
        if let Some(old) = self.current.replace(image) {
            // Free the previous frame's atlas tile now; nothing draws it after this.
            let _ = window.drop_image(old);
        }
        self.frames += 1;
        if self.frames.is_multiple_of(150) && std::env::var_os("APM_VIDEO_DEBUG").is_some() {
            let now = Instant::now();
            if let Some(t) = self.debug_mark.replace(now) {
                eprintln!("background video: {:.1} frames/s shown", 150.0 / (now - t).as_secs_f64());
            }
        }
        cx.notify();
    }

    fn clear(&mut self, window: &mut Window) {
        if let Some(old) = self.current.take() {
            let _ = window.drop_image(old);
        }
        self.luminance = None;
        self.preparing = false;
    }
}

/// The current frame as a full-size layer (cover fit), for the shell to place under the UI.
/// Drawing the same frame twice (under the wizard as well) reuses one atlas tile.
pub fn layer(frame: Arc<RenderImage>) -> gpui::Div {
    div().absolute().top_0().left_0().size_full().child(img(frame).size_full().object_fit(ObjectFit::Cover))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_covers_and_downscales() {
        let p = Params { width: 1280, height: 800, blur: 0.0 };
        // Never above the video's own size, nor above MAX_FRAME a side.
        assert_eq!(p.output_size(640, 360), (640, 360));
        assert_eq!(p.output_size(1280, 720), (1024, 576));
        assert_eq!(p.output_size(3840, 2160), (1024, 576));
        let blurred = Params { blur: 12.0, ..p };
        assert_eq!(blurred.downscale(), 6.0);
        assert_eq!(blurred.output_size(3840, 2160), (236, 132));
        assert!((blurred.residual_sigma() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn large_videos_get_a_720p_copy() {
        assert!(!needs_proxy(1280, 720));
        assert!(!needs_proxy(720, 1280), "portrait 720p has 720p's pixels");
        assert!(!needs_proxy(960, 540));
        assert!(needs_proxy(1920, 1080));
        assert!(needs_proxy(3840, 2160));
        assert_eq!(proxy_size(3840, 2160), (1280, 720));
        assert_eq!(proxy_size(1920, 1080), (1280, 720));
        assert_eq!(proxy_size(1080, 1920), (720, 1280));
        // Odd aspect: even dimensions, at most 720p's pixels.
        let (w, h) = proxy_size(2560, 1080);
        assert!(w % 2 == 0 && h % 2 == 0 && (w as f64 * h as f64) <= PROXY_PIXELS, "{w}x{h}");
        assert!(((w as f64 / h as f64) - 2560.0 / 1080.0).abs() < 0.01);
        // Never upscaled.
        assert_eq!(proxy_size(640, 360), (640, 360));
    }

    #[test]
    fn copy_name_follows_the_file() {
        let dir = std::env::temp_dir().join(format!("apm-proxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("video 1.mp4");
        std::fs::write(&src, b"abc").unwrap();
        let cache = dir.join(CACHE_DIR);
        let a = proxy_path(&src, &cache).unwrap();
        assert_eq!(a.parent(), Some(cache.as_path()));
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("video_1-3-") && name.ends_with(".mp4"), "{name}");
        // A different file (size) gets a different copy.
        std::fs::write(&src, b"abcd").unwrap();
        assert_ne!(proxy_path(&src, &cache).unwrap(), a);
        assert!(proxy_path(&dir.join("missing.mp4"), &cache).is_none());
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("old.mp4"), b"x").unwrap();
        forget_cache(&cache);
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
