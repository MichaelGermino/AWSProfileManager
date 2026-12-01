//! Windows decoder: Media Foundation source reader.
//!
//! Playback is **software decode, NV12 out**: the decoder's own NV12 frames are scaled and
//! converted to BGRA on the CPU at the small output size ([`super::nv12_to_bgra`], ~1–2 ms). No
//! video processor, no D3D device: the smallest pipeline. Formats the decoder cannot hand out as
//! NV12 fall back to the video processor (RGB32).
//!
//! Videos larger than 720p are not played as they are. They are converted once to a ≤720p,
//! ≤30 fps copy ([`transcode`], cached in `<app data>/background-cache`, see
//! [`super::proxy_path`]) and the copy is played. The frame on screen is never larger than
//! `MAX_FRAME` a side (and ~236 px wide when blurred), so the copy looks the same and costs a
//! fraction of the original to decode. While the copy is made, the original's first frame is shown
//! as a still; the copy starts on that frame, so playback starting is the only visible change.
//!
//! Large videos used to be decoded on the GPU (DXVA) instead. On a laptop's integrated GPU the
//! decoder's surfaces are system memory charged to this process: a 4K video measured ~1.7 GB at
//! start-up on an ordinary work laptop (on an NVIDIA desktop, +300 MB peak and +200 MB steady).
//! `APM_VIDEO_HW=1` still forces the GPU path, for measurement; `APM_VIDEO_PROXY=0` plays a large
//! video directly instead of from the copy.
//!
//! Playback runs in low-latency mode (the decoder hands frames out as soon as they are decoded
//! instead of keeping a reorder queue: measured −20 MB hardware, −70 MB software), selects only the
//! video stream (audio is never decoded), and loops by seeking to 0 at end of stream, so playback
//! follows the stream's real end rather than the header's duration (fragmented MP4s whose header is
//! short play fully).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc::Sender;
use futures::SinkExt as _;
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::{blur_bgra, mean_luminance, nv12_to_bgra, render_image, Control, Msg, Nv12, Params, Wake};

/// Never more than this many frames a second (a 60 fps video shows every other frame; its copy
/// keeps only those).
const MAX_FPS: f64 = 30.0;

/// The copy's H.264 bitrate. Plenty for 720p30 that is shown blurred, or at most 1024 px wide.
const PROXY_BITRATE: u32 = 2_500_000;

pub(super) fn run(path: PathBuf, cache_dir: PathBuf, ctl: Arc<Control>, mut tx: Sender<Msg>) {
    let result = unsafe { run_inner(&path, &cache_dir, &ctl, &mut tx) };
    if let Err(e) = result {
        if !ctl.stopped() {
            let _ = futures::executor::block_on(tx.send(Msg::Failed(format!("{}: {}", path.display(), e.message()))));
        }
    }
}

fn fail(what: &str) -> windows::core::Error {
    windows::core::Error::new(windows::core::HRESULT(0x8000_4005u32 as i32), what)
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct MfGuard;
impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

fn env_is(name: &str, value: &str) -> bool {
    std::env::var(name).map(|v| v == value).unwrap_or(false)
}

/// A D3D11 device (video support) wrapped in a DXGI device manager, for DXVA decode.
unsafe fn device_manager() -> windows::core::Result<(IMFDXGIDeviceManager, ID3D11Device)> {
    let mut device = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        None,
    )?;
    let device = device.ok_or_else(|| fail("no D3D11 device"))?;
    // The decoder uses the device from Media Foundation's own threads.
    let mt: ID3D11Multithread = device.cast()?;
    let _ = mt.SetMultithreadProtected(true);
    let mut token = 0u32;
    let mut manager = None;
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager = manager.ok_or_else(|| fail("no DXGI device manager"))?;
    manager.ResetDevice(&device, token)?;
    Ok((manager, device))
}

/// What the reader hands out.
enum Format {
    /// The decoder's NV12; we scale and convert. `coded_height` is the surface height (the UV plane
    /// starts after that many rows), `width`/`height` the visible picture.
    Nv12 { width: u32, height: u32, coded_height: u32, bt709: bool, full_range: bool },
    /// BGRX from the video processor, already at the requested size.
    Rgb32 { width: u32, height: u32 },
}

struct Pipeline {
    reader: IMFSourceReader,
    /// Kept alive for the reader's lifetime (DXVA).
    _device: Option<(IMFDXGIDeviceManager, ID3D11Device)>,
    hardware: bool,
    /// Opened with the video processor, so RGB32 output is available.
    processing: bool,
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Open the file. `hardware` adds a D3D11 device for DXVA decode, and with it the video processor
/// (on the GPU), so only the small finished RGB32 frame is read back; software decode hands out
/// NV12 and we scale on the CPU (`video_processing` is the fallback for formats without NV12, and
/// what [`transcode`] scales with).
unsafe fn open(path: &Path, hardware: bool, video_processing: bool) -> windows::core::Result<Pipeline> {
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 4)?;
    let attrs = attrs.ok_or_else(|| fail("no attributes"))?;
    attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
    let device = if hardware { device_manager().ok() } else { None };
    let processing = video_processing || device.is_some();
    if processing {
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
    }
    if let Some((manager, _)) = &device {
        attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, manager)?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
    }
    let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)?;
    reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    reader.SetStreamSelection(STREAM, true)?;
    Ok(Pipeline { reader, hardware: device.is_some(), processing, _device: device })
}

/// The stream's frame size and frame rate (numerator, denominator; 30/1 when the file has none).
unsafe fn native_info(reader: &IMFSourceReader) -> windows::core::Result<((u32, u32), (u32, u32))> {
    let native = reader.GetNativeMediaType(STREAM, 0)?;
    let size = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE)?);
    let rate = native.GetUINT64(&MF_MT_FRAME_RATE).ok().map(unpack).filter(|(n, d)| *n > 0 && *d > 0).unwrap_or((MAX_FPS as u32, 1));
    Ok((size, rate))
}

unsafe fn video_type(subtype: &windows::core::GUID, size: Option<(u32, u32)>) -> windows::core::Result<IMFMediaType> {
    let mt = MFCreateMediaType()?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    if let Some((w, h)) = size {
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    }
    Ok(mt)
}

/// The current output type as a [`Format`].
unsafe fn current_format(reader: &IMFSourceReader) -> windows::core::Result<Format> {
    let cur = reader.GetCurrentMediaType(STREAM)?;
    let (w, h) = unpack(cur.GetUINT64(&MF_MT_FRAME_SIZE)?);
    if cur.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
        return Ok(Format::Rgb32 { width: w, height: h });
    }
    // The visible picture when the surface is padded (1080p decodes into 1088 rows).
    let (vw, vh) = {
        let mut area = MFVideoArea::default();
        let ok = cur
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, std::slice::from_raw_parts_mut(&mut area as *mut _ as *mut u8, std::mem::size_of::<MFVideoArea>()), None)
            .is_ok();
        if ok && area.Area.cx > 0 && area.Area.cy > 0 && area.OffsetX.value == 0 && area.OffsetY.value == 0 {
            ((area.Area.cx as u32).min(w), (area.Area.cy as u32).min(h))
        } else {
            (w, h)
        }
    };
    let matrix = cur.GetUINT32(&MF_MT_YUV_MATRIX).ok();
    let bt709 = match matrix {
        Some(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => false,
        Some(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => true,
        _ => vh >= 720,
    };
    let full_range = cur.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok() == Some(MFNominalRange_0_255.0 as u32);
    Ok(Format::Nv12 { width: vw, height: vh, coded_height: h, bt709, full_range })
}

/// Pick the output: NV12 straight from the decoder, or (if it refuses, or the GPU path / `rgb32`
/// forces it) RGB32 at `size` through the video processor. Returns `None` when this reader cannot
/// do NV12 and was opened without video processing (the caller reopens with it).
unsafe fn configure(p: &Pipeline, size: (u32, u32)) -> windows::core::Result<Option<Format>> {
    let force_rgb32 = p.hardware || env_is("APM_VIDEO_PATH", "rgb32");
    if !force_rgb32 && p.reader.SetCurrentMediaType(STREAM, None, &video_type(&MFVideoFormat_NV12, None)?).is_ok() {
        return current_format(&p.reader).map(Some);
    }
    if !p.processing {
        return Ok(None);
    }
    if p.reader.SetCurrentMediaType(STREAM, None, &video_type(&MFVideoFormat_RGB32, Some(size))?).is_err() {
        p.reader.SetCurrentMediaType(STREAM, None, &video_type(&MFVideoFormat_RGB32, None)?)?;
    }
    current_format(&p.reader).map(Some)
}

/// Configure `pipeline`'s output for `size`, reopening `path` with the video processor if the
/// decoder cannot hand out NV12.
unsafe fn configure_or_reopen(pipeline: &mut Pipeline, path: &Path, size: (u32, u32)) -> windows::core::Result<Format> {
    if let Some(f) = configure(pipeline, size)? {
        return Ok(f);
    }
    *pipeline = open(path, pipeline.hardware, true)?;
    configure(pipeline, size)?.ok_or_else(|| fail("no output format"))
}

/// The frame size to produce for `format` and the blur left to apply at that size.
fn output_of(format: &Format, params: &Params, size: (u32, u32)) -> ((u32, u32), f32) {
    let out = match *format {
        Format::Nv12 { width, height, .. } => params.output_size(width, height),
        Format::Rgb32 { width, height } => (width, height),
    };
    // The blur applies at the size the frame is drawn from.
    (out, params.residual_sigma() * out.0 as f32 / size.0.max(1) as f32)
}

/// Lock a sample's buffer as (scan line 0, pitch, bytes available) and run `f` on it.
unsafe fn with_pixels<R>(sample: &IMFSample, f: impl FnOnce(*const u8, isize, usize) -> R) -> windows::core::Result<R> {
    let buffer = sample.ConvertToContiguousBuffer()?;
    // A 2D buffer reports its real pitch (GPU surfaces are padded; negative = bottom-up).
    if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
        let (mut scan0, mut pitch) = (std::ptr::null_mut(), 0i32);
        b2.Lock2D(&mut scan0, &mut pitch)?;
        let len = b2.GetContiguousLength().unwrap_or(0) as usize;
        let r = f(scan0, pitch as isize, len);
        b2.Unlock2D()?;
        Ok(r)
    } else {
        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
        buffer.Lock(&mut p, None, Some(&mut len))?;
        let r = f(p, 0, len as usize);
        buffer.Unlock()?;
        Ok(r)
    }
}

/// Run `f` on an NV12 sample's planes (`format` must be [`Format::Nv12`]).
unsafe fn with_nv12(sample: &IMFSample, format: &Format, f: impl FnOnce(&Nv12)) -> windows::core::Result<()> {
    let Format::Nv12 { width, height, coded_height, bt709, full_range } = *format else { return Err(fail("not NV12")) };
    let ok = with_pixels(sample, |scan0, pitch, len| {
        let pitch = if pitch > 0 { pitch as usize } else { width as usize };
        let y_len = pitch * coded_height as usize;
        let uv_len = pitch * (height as usize).div_ceil(2);
        if scan0.is_null() || (len != 0 && len < y_len + uv_len) {
            return false;
        }
        let y = std::slice::from_raw_parts(scan0, y_len);
        let uv = std::slice::from_raw_parts(scan0.add(y_len), uv_len);
        f(&Nv12 { y, uv, pitch, width: width as usize, height: height as usize, bt709, full_range });
        true
    })?;
    if ok {
        Ok(())
    } else {
        Err(fail("unexpected NV12 buffer"))
    }
}

/// The frame as BGRA at `out` size (NV12) or at the reader's size (RGB32); alpha 255.
unsafe fn frame_bgra(sample: &IMFSample, format: &Format, out: (u32, u32), bgra: &mut Vec<u8>) -> windows::core::Result<(u32, u32)> {
    match *format {
        Format::Nv12 { .. } => {
            with_nv12(sample, format, |src| nv12_to_bgra(src, out.0 as usize, out.1 as usize, bgra))?;
            Ok(out)
        }
        Format::Rgb32 { width, height } => {
            let (w, h) = (width as usize, height as usize);
            let row = w * 4;
            bgra.clear();
            bgra.resize(row * h, 0);
            let ok = with_pixels(sample, |scan0, pitch, len| {
                let pitch = if pitch != 0 { pitch } else { row as isize };
                if scan0.is_null() || (pitch > 0 && len != 0 && len < row * h) {
                    return false;
                }
                for y in 0..h {
                    let src = std::slice::from_raw_parts(scan0.offset(y as isize * pitch), row);
                    let dst = &mut bgra[y * row..(y + 1) * row];
                    dst.copy_from_slice(src);
                    for px in dst.as_chunks_mut::<4>().0 {
                        px[3] = 255; // RGB32 leaves the 4th byte undefined
                    }
                }
                true
            })?;
            if !ok {
                return Err(fail("unexpected RGB32 buffer"));
            }
            Ok((width, height))
        }
    }
}

/// Convert, blur and wrap one decoded sample for the window.
unsafe fn to_image(
    sample: &IMFSample,
    format: &Format,
    out: (u32, u32),
    sigma: f32,
    bgra: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> windows::core::Result<Option<(Arc<gpui::RenderImage>, f32)>> {
    let (w, h) = frame_bgra(sample, format, out, bgra)?;
    blur_bgra(bgra, w as usize, h as usize, sigma, scratch);
    let luma = mean_luminance(bgra);
    // The frame moves into the image (GPUI owns it from here); keep the buffer's capacity for the
    // next one only when nothing else needs it.
    let frame = std::mem::replace(bgra, Vec::with_capacity((w * h * 4) as usize));
    Ok(render_image(w, h, frame).map(|image| (image, luma)))
}

unsafe fn run_inner(path: &Path, cache_dir: &Path, ctl: &Control, tx: &mut Sender<Msg>) -> windows::core::Result<()> {
    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    let _com = ComGuard;
    MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
    let _mf = MfGuard;
    let hardware = env_is("APM_VIDEO_HW", "1");
    let use_proxy = !hardware && !env_is("APM_VIDEO_PROXY", "0");

    // One pipeline in the common cases: the cached copy straight away, or a video small enough to
    // play as it is.
    let proxy = super::proxy_path(path, cache_dir).filter(|_| use_proxy);
    if let Some(proxy) = proxy.as_ref().filter(|p| p.exists()) {
        if let Ok(pipeline) = open(proxy, false, false) {
            return play(proxy, pipeline, ctl, tx);
        }
    }
    let mut pipeline = open(path, hardware, hardware)?;
    if let Some(proxy) = proxy {
        let ((vw, vh), _) = native_info(&pipeline.reader)?;
        if super::needs_proxy(vw, vh) {
            // The first frame as a still, while the copy is made; best effort.
            if let Err(e) = show_first_frame(&mut pipeline, path, (vw, vh), ctl, tx) {
                eprintln!("background video: no still frame: {}", e.message());
            }
            drop(pipeline);
            let _ = futures::executor::block_on(tx.send(Msg::Preparing(true)));
            let started = Instant::now();
            let made = make_proxy(path, &proxy, cache_dir, ctl);
            let _ = futures::executor::block_on(tx.send(Msg::Preparing(false)));
            match made {
                Ok(false) => return Ok(()), // stopped
                Ok(true) => {
                    if std::env::var_os("APM_VIDEO_DEBUG").is_some() {
                        eprintln!("background video: {vw}x{vh} copied to {} in {:.1} s", proxy.display(), started.elapsed().as_secs_f64());
                    }
                    return play(&proxy, open(&proxy, false, false)?, ctl, tx);
                }
                Err(e) => {
                    // Play the original rather than nothing; still the software decoder.
                    eprintln!("background video: could not make a smaller copy, playing the original: {}", e.message());
                    pipeline = open(path, false, false)?;
                }
            }
        }
    }
    play(path, pipeline, ctl, tx)
}

/// Decode the first frame and send it, so the window has a background while the copy is made.
unsafe fn show_first_frame(pipeline: &mut Pipeline, path: &Path, (vw, vh): (u32, u32), ctl: &Control, tx: &mut Sender<Msg>) -> windows::core::Result<()> {
    let params = ctl.params();
    let size = params.output_size(vw, vh);
    let format = configure_or_reopen(pipeline, path, size)?;
    let (out, sigma) = output_of(&format, &params, size);
    for _ in 0..30 {
        if ctl.stopped() {
            return Ok(());
        }
        let (mut flags, mut ts) = (0u32, 0i64);
        let mut sample: Option<IMFSample> = None;
        pipeline.reader.ReadSample(STREAM, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
        if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0 {
            break;
        }
        let Some(sample) = sample else { continue };
        let (mut bgra, mut scratch) = (Vec::new(), Vec::new());
        if let Some((image, luma)) = to_image(&sample, &format, out, sigma, &mut bgra, &mut scratch)? {
            let _ = futures::executor::block_on(tx.send(Msg::Frame(image, luma)));
        }
        break;
    }
    Ok(())
}

/// Make the copy of `source` at `proxy`: the cache folder holds only this one (older copies and a
/// half-written one from an interrupted run are removed first), written under a temporary name and
/// renamed when complete, so a copy that exists is always whole. `Ok(false)`: stopped.
fn make_proxy(source: &Path, proxy: &Path, cache_dir: &Path, ctl: &Control) -> windows::core::Result<bool> {
    let io = |e: std::io::Error| fail(&e.to_string());
    std::fs::create_dir_all(cache_dir).map_err(io)?;
    super::forget_cache(cache_dir);
    let part = proxy.with_extension("part");
    let result = unsafe { transcode(source, &part, ctl) };
    match result {
        Ok(true) => {
            std::fs::rename(&part, proxy).map_err(io)?;
            Ok(true)
        }
        other => {
            let _ = std::fs::remove_file(&part);
            other
        }
    }
}

/// Convert `source` to H.264 MP4 at `dest`: at most 720p ([`super::proxy_size`]), at most 30 fps,
/// no audio. Software decode, scaled on the CPU ([`super::nv12_scale`]; the video processor only
/// for a format the decoder cannot hand out as NV12), encoded by the sink writer's H.264 encoder.
/// Both ends in low-latency mode, which keeps the encoder from queueing frames (−250 MB at 4K).
/// `Ok(false)`: stopped.
unsafe fn transcode(source: &Path, dest: &Path, ctl: &Control) -> windows::core::Result<bool> {
    let mut pipeline = open(source, false, false)?;
    let ((vw, vh), (num, den)) = native_info(&pipeline.reader)?;
    let (ow, oh) = super::proxy_size(vw, vh);
    let fps = num as f64 / den as f64;
    let (rate_n, rate_d) = if fps > MAX_FPS + 0.5 { (MAX_FPS as u32, 1) } else { (num, den) };
    let progressive = MFVideoInterlace_Progressive.0 as u32;

    // `Some`: the decoder's NV12, scaled here. `None`: the video processor scales to NV12.
    let native = match configure(&pipeline, (ow, oh))? {
        Some(f @ Format::Nv12 { .. }) => Some(f),
        _ => {
            pipeline = open(source, false, true)?;
            let decoded = video_type(&MFVideoFormat_NV12, Some((ow, oh)))?;
            decoded.SetUINT32(&MF_MT_INTERLACE_MODE, progressive)?;
            pipeline.reader.SetCurrentMediaType(STREAM, None, &decoded)?;
            let (cw, ch) = unpack(pipeline.reader.GetCurrentMediaType(STREAM)?.GetUINT64(&MF_MT_FRAME_SIZE)?);
            if (cw, ch) != (ow, oh) {
                return Err(fail(&format!("the video processor gave {cw}x{ch}, not {ow}x{oh}")));
            }
            None
        }
    };
    let reader = &pipeline.reader;
    let mut scaled = Vec::new();

    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 2)?;
    let attrs = attrs.ok_or_else(|| fail("no attributes"))?;
    attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
    attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
    let writer = MFCreateSinkWriterFromURL(&HSTRING::from(dest.as_os_str()), None, &attrs)?;
    let encoded = video_type(&MFVideoFormat_H264, Some((ow, oh)))?;
    encoded.SetUINT32(&MF_MT_AVG_BITRATE, PROXY_BITRATE)?;
    encoded.SetUINT32(&MF_MT_INTERLACE_MODE, progressive)?;
    encoded.SetUINT64(&MF_MT_FRAME_RATE, pack(rate_n, rate_d))?;
    let stream = writer.AddStream(&encoded)?;
    let input = video_type(&MFVideoFormat_NV12, Some((ow, oh)))?;
    input.SetUINT32(&MF_MT_INTERLACE_MODE, progressive)?;
    input.SetUINT64(&MF_MT_FRAME_RATE, pack(rate_n, rate_d))?;
    writer.SetInputMediaType(stream, &input, None)?;
    writer.BeginWriting()?;

    // Keep frames at least this far apart (100 ns units; 90% of the interval, as playback does).
    let min_gap = (1e7 / fps.min(MAX_FPS) * 0.9) as i64;
    let duration = (1e7 * rate_d as f64 / rate_n as f64) as i64;
    let mut first: Option<i64> = None;
    let mut last_kept: Option<i64> = None;
    // Decode and scale time, frames read and written, for APM_VIDEO_DEBUG. (Encoding is
    // asynchronous, so its cost shows up in neither.)
    let (mut t_read, mut t_scale, mut read, mut written) = (Duration::ZERO, Duration::ZERO, 0u32, 0u32);
    loop {
        if ctl.stopped() {
            return Ok(false);
        }
        let t0 = Instant::now();
        let (mut flags, mut ts) = (0u32, 0i64);
        let mut sample: Option<IMFSample> = None;
        reader.ReadSample(STREAM, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
        t_read += t0.elapsed();
        read += 1;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(fail("decode error"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            return Err(fail("the video changes format part-way"));
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        let Some(sample) = sample else { continue };
        if let Some(prev) = last_kept {
            if ts - prev < min_gap && ts >= prev {
                continue;
            }
        }
        let start = *first.get_or_insert(ts);
        let t1 = Instant::now();
        // Always a new sample of plain memory, so the decoder's own sample goes back to its pool
        // at once instead of waiting in the encoder.
        let copy = match &native {
            Some(format) => {
                with_nv12(&sample, format, |src| super::nv12_scale(src, ow as usize, oh as usize, &mut scaled))?;
                memory_sample(&scaled)?
            }
            None => copy_sample(&sample)?,
        };
        drop(sample);
        t_scale += t1.elapsed();
        copy.SetSampleTime((ts - start).max(0))?;
        copy.SetSampleDuration(duration)?;
        writer.WriteSample(stream, &copy)?;
        written += 1;
        last_kept = Some(ts);
    }
    if last_kept.is_none() {
        return Err(fail("no video frames"));
    }
    writer.Finalize()?;
    if std::env::var_os("APM_VIDEO_DEBUG").is_some() {
        eprintln!("background video: copy decoded {read} frames in {:.1} s, scaled {written} in {:.1} s", t_read.as_secs_f64(), t_scale.as_secs_f64());
    }
    Ok(true)
}

/// A new sample holding a copy of `bytes`.
unsafe fn memory_sample(bytes: &[u8]) -> windows::core::Result<IMFSample> {
    let len = bytes.len() as u32;
    let dst = MFCreateMemoryBuffer(len)?;
    let mut dp = std::ptr::null_mut();
    dst.Lock(&mut dp, None, None)?;
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dp, bytes.len());
    dst.Unlock()?;
    dst.SetCurrentLength(len)?;
    let out = MFCreateSample()?;
    out.AddBuffer(&dst)?;
    Ok(out)
}

/// The sample's pixels in a new sample of plain memory.
unsafe fn copy_sample(sample: &IMFSample) -> windows::core::Result<IMFSample> {
    let src = sample.ConvertToContiguousBuffer()?;
    let (mut sp, mut len) = (std::ptr::null_mut(), 0u32);
    src.Lock(&mut sp, None, Some(&mut len))?;
    let made = memory_sample(std::slice::from_raw_parts(sp, len as usize));
    src.Unlock()?;
    made
}

/// Play `path` (already opened as `pipeline`) until stopped.
unsafe fn play(path: &Path, mut pipeline: Pipeline, ctl: &Control, tx: &mut Sender<Msg>) -> windows::core::Result<()> {
    let debug = std::env::var_os("APM_VIDEO_DEBUG").is_some();
    let ((mut vw, mut vh), (num, den)) = native_info(&pipeline.reader)?;
    let fps = num as f64 / den as f64;
    // Skip frames closer together than this (90% of the interval, so jittery timestamps in a
    // 30 fps file are not dropped).
    let min_gap = (1e7 / fps.min(MAX_FPS) * 0.9) as i64;

    let mut generation = u64::MAX;
    let mut format: Option<Format> = None;
    let mut out = (vw, vh);
    let mut sigma = 0.0f32;
    let mut bgra = Vec::new();
    let mut scratch = Vec::new();
    // Wall-clock time of timestamp 0 in the current loop.
    let mut origin = Instant::now();
    let mut last_sent: Option<i64> = None;
    let mut frames_this_loop = 0u64;
    // (decode, convert + blur) time over the last `n` shown frames, for APM_VIDEO_DEBUG.
    let mut stats = (Duration::ZERO, Duration::ZERO, 0u32);

    loop {
        let params = match ctl.wait_runnable() {
            Wake::Stop => return Ok(()),
            Wake::Run { paused_for, params, generation: g } => {
                origin += paused_for;
                if g == generation {
                    None
                } else {
                    generation = g;
                    Some(params)
                }
            }
        };
        if let Some(params) = params {
            let size = params.output_size(vw, vh);
            let f = match format {
                // Only the video processor's output depends on the size.
                Some(Format::Nv12 { .. }) => format.take().unwrap(),
                _ => configure_or_reopen(&mut pipeline, path, size)?,
            };
            if let Format::Nv12 { width, height, .. } = f {
                (vw, vh) = (width, height);
            }
            (out, sigma) = output_of(&f, &params, size);
            if debug {
                let kind = match f {
                    Format::Nv12 { .. } => "NV12 + CPU scale",
                    _ => "RGB32 via video processor",
                };
                eprintln!(
                    "background video: {} {vw}x{vh} @ {fps:.2} fps, {} decode, {kind}, output {}x{}, blur σ {sigma:.1}",
                    path.display(),
                    if pipeline.hardware { "hardware" } else { "software" },
                    out.0,
                    out.1
                );
            }
            format = Some(f);
        }
        let Some(fmt) = format.as_ref() else { return Err(fail("no output format")) };

        let t_read = Instant::now();
        let (mut flags, mut ts) = (0u32, 0i64);
        let mut sample: Option<IMFSample> = None;
        pipeline.reader.ReadSample(STREAM, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(fail("decode error"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            format = Some(current_format(&pipeline.reader)?);
            generation = u64::MAX; // recompute the output size on the next frame
            continue;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            if frames_this_loop == 0 && last_sent.is_none() {
                return Err(fail("no video frames"));
            }
            pipeline.reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(0i64))?;
            origin = Instant::now();
            last_sent = None;
            frames_this_loop = 0;
            continue;
        }
        let Some(sample) = sample else { continue };
        frames_this_loop += 1;
        if let Some(prev) = last_sent {
            if ts - prev < min_gap && ts >= prev {
                continue;
            }
        }

        let due = origin + Duration::from_nanos(ts.max(0) as u64 * 100);
        let now = Instant::now();
        if now > due + Duration::from_millis(250) {
            // Far behind (a stall, or the machine was busy): resync instead of racing to catch up.
            origin = now - Duration::from_nanos(ts.max(0) as u64 * 100);
        }

        let read_time = t_read.elapsed();
        let t_convert = Instant::now();
        let converted = to_image(&sample, fmt, out, sigma, &mut bgra, &mut scratch)?;
        drop(sample);
        let Some((image, luma)) = converted else { continue };
        if debug {
            stats = (stats.0 + read_time, stats.1 + t_convert.elapsed(), stats.2 + 1);
            if stats.2 == 150 {
                let ms = |d: Duration| d.as_secs_f64() * 1000.0 / 150.0;
                eprintln!("background video: per shown frame: decode {:.2} ms, convert + blur {:.2} ms", ms(stats.0), ms(stats.1));
                stats = (Duration::ZERO, Duration::ZERO, 0);
            }
        }

        let mut due = due;
        loop {
            ctl.sleep_until(due, generation);
            match ctl.wait_runnable() {
                Wake::Stop => return Ok(()),
                // Paused while waiting: shift the clock by the pause and wait out the rest.
                Wake::Run { paused_for, .. } if paused_for > Duration::from_millis(1) => {
                    origin += paused_for;
                    due += paused_for;
                }
                _ => break,
            }
        }
        if futures::executor::block_on(tx.send(Msg::Frame(image, luma))).is_err() {
            return Ok(()); // the window is gone
        }
        last_sent = Some(ts);
    }
}
