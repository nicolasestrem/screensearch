//! The WGC capture worker (`03 §3`): a dedicated COM-initialized thread that owns a
//! per-monitor D3D11 device + Windows.Graphics.Capture session, and on each request
//! reads back the latest frame, applies the diff gate, and returns the *changed*
//! frames. Living on one thread keeps the (non-thread-safe) D3D11 device contexts
//! correctly serialized (`01 §6`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{bail, Result};
use image::RgbaImage;
use tokio::sync::oneshot;
use traits::{CaptureConfig, MonitorInfo};

use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::diff::{self, Fingerprint};
use crate::monitors::{self, EnumeratedMonitor};

/// A captured, changed frame's pixels (RGBA8) plus metadata, handed back to the
/// async side which wraps it into a `CapturedFrame`.
pub struct FrameData {
    pub monitor_index: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub content_hash: String,
}

/// What one monitor produced in one cycle. Every silent path of the old `Ok(None)` is now a
/// distinguishable outcome so the kernel can count it (`03 §9`, A158).
pub enum MonitorResult {
    /// A changed frame (or a demanded one past the diff gate).
    Frame(FrameData),
    /// WGC delivered a frame and the diff gate rejected it.
    Unchanged,
    /// WGC delivered nothing: an empty pool or a surface-less frame.
    NoFrame,
    /// The read-back failed (logged by the worker, never with screen content).
    Error,
}

/// One capture request; the worker replies with one [`MonitorResult`] per captured monitor.
///
/// `bypass_for` is the 0.3.0 mark-this-moment demand (`03 §7b`, D8): the monitor index
/// (if any) whose diff gate must be bypassed for this one cycle so a demanded frame is
/// never dropped as "unchanged". `None` = the normal diff-gated cycle. Only that one
/// monitor bypasses; every other monitor stays changed-only, so one `capture_now`
/// yields exactly one guaranteed frame plus any genuinely-changed others.
pub struct CaptureRequest {
    pub resp: oneshot::Sender<Result<Vec<(u32, MonitorResult)>>>,
    pub bypass_for: Option<u32>,
    /// Monitors not to read this cycle (a ScreenSearch window covers them, `03 §7k`); they
    /// get no result.
    pub skip: Vec<u32>,
    /// A liveness probe (`03 §7k` trigger 4): a monitor whose pool is empty recreates it and
    /// waits briefly for a frame ([`MonitorState::grab_after_recreate`]) before reporting
    /// `NoFrame`. The diff gate still applies, so a static screen reads `Unchanged`.
    pub probe: bool,
}

/// Worker thread entry point. Initializes COM, sets up per-monitor capture, reports
/// the monitor list back via `ready`, then services requests until the channel
/// closes. `item_closed` is set when any captured monitor's capture item closes (a display
/// went away or was reconfigured, `03 §7k`).
pub fn worker_main(
    config: CaptureConfig,
    req_rx: mpsc::Receiver<CaptureRequest>,
    ready: mpsc::Sender<Result<Vec<MonitorInfo>>>,
    item_closed: Arc<AtomicBool>,
) {
    // SAFETY: WGC/D3D interop must run on a COM-initialized thread (`01 §6`).
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

    let mut monitors = match setup(&config, &item_closed) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready.send(Err(e));
            unsafe { CoUninitialize() };
            return;
        }
    };
    let infos: Vec<MonitorInfo> = monitors.iter().map(|m| m.info.clone()).collect();
    let _ = ready.send(Ok(infos));

    while let Ok(req) = req_rx.recv() {
        let mut results = Vec::with_capacity(monitors.len());
        for ms in monitors.iter_mut() {
            if req.skip.contains(&ms.info.index) {
                continue;
            }
            // The demanded monitor (if this is a capture_now) bypasses its diff gate; all
            // others stay changed-only (`03 §7b`, D8).
            let bypass = req.bypass_for == Some(ms.info.index);
            let result = match ms.capture_changed(bypass, req.probe) {
                Ok(result) => result,
                Err(e) => {
                    tracing::warn!(monitor = ms.info.index, error = %e, "capture: readback failed");
                    MonitorResult::Error
                }
            };
            results.push((ms.info.index, result));
        }
        let _ = req.resp.send(Ok(results));
    }

    for ms in &monitors {
        let _ = ms.item.RemoveClosed(ms.closed_token);
        let _ = ms.session.Close();
        let _ = ms.pool.Close();
    }
    // SAFETY: pair the CoInitializeEx above.
    unsafe { CoUninitialize() };
}

fn setup(config: &CaptureConfig, item_closed: &Arc<AtomicBool>) -> Result<Vec<MonitorState>> {
    let all = monitors::enumerate();
    if all.is_empty() {
        bail!("no monitors found");
    }
    let selected: Vec<EnumeratedMonitor> = all
        .into_iter()
        .filter(|m| config.monitors.is_empty() || config.monitors.contains(&m.info.index))
        .collect();
    if selected.is_empty() {
        bail!(
            "no monitors match the capture.monitors filter {:?}",
            config.monitors
        );
    }
    selected
        .into_iter()
        .map(|em| MonitorState::new(em, config.diff_threshold, item_closed.clone()))
        .collect()
}

/// Per-monitor capture state: its own D3D11 device/context and WGC session, plus
/// the previous fingerprint for the diff gate.
struct MonitorState {
    info: MonitorInfo,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    // Kept alive for the session's lifetime (WGC holds it internally); also used to
    // recreate the frame pool for a `capture_now` demand on a static screen.
    d3d_device: IDirect3DDevice,
    // The capture item (the monitor). Retained so the pool can be recreated at the
    // monitor's current size to force a fresh full frame when the pool is empty
    // (static-screen `capture_now`, `03 §7b`).
    item: GraphicsCaptureItem,
    /// Registration of the item's `Closed` handler, removed at teardown.
    closed_token: i64,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    prev: Option<Fingerprint>,
    diff_threshold: f32,
}

impl MonitorState {
    fn new(
        em: EnumeratedMonitor,
        diff_threshold: f32,
        item_closed: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (device, context) = create_d3d_device()?;
        let d3d_device = create_winrt_device(&device)?;

        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: standard WGC item creation from an HMONITOR.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(em.hmonitor)? };
        let size = item.Size()?;
        // The item closes when its display goes away or is reconfigured. The handler runs on
        // a WinRT thread, so it only sets a flag; the capture source turns it into a topology
        // signal on its next cycle (`03 §7k`).
        let closed_token = item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                item_closed.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )?;

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        // Drop the capture border where supported (Win11+); harmless if it fails.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;

        Ok(Self {
            info: em.info,
            device,
            context,
            d3d_device,
            item,
            closed_token,
            pool,
            session,
            prev: None,
            diff_threshold,
        })
    }

    /// Reads the latest frame and returns it only if it changed past the threshold —
    /// unless `bypass` is set (a `capture_now` demand for this monitor, `03 §7b`/D8),
    /// in which case the frame is always returned. Either way `prev` is updated so the
    /// next diff is relative to this frame.
    ///
    /// On a truly static screen the WGC pool is empty (nothing changed since the last
    /// read), so a plain `grab_latest` returns `None`. A demanded frame must never be
    /// dropped, so under `bypass` we recreate the pool — which makes WGC redeliver the
    /// current desktop content as a fresh full frame — and retry briefly; only a real
    /// device failure then yields an error.
    ///
    /// A `probe` (`03 §7k` trigger 4) recreates the pool the same way but keeps the diff
    /// gate: a frame that arrives proves the source alive (`Frame` or `Unchanged`), and one
    /// that does not arrive within the bounded wait reads `NoFrame`.
    fn capture_changed(&mut self, bypass: bool, probe: bool) -> Result<MonitorResult> {
        let img = match self.grab_latest()? {
            Some(img) => img,
            None if bypass => match self.grab_after_recreate()? {
                Some(img) => img,
                None => bail!("no frame available from the capture device"),
            },
            None if probe => match self.grab_after_recreate()? {
                Some(img) => img,
                None => return Ok(MonitorResult::NoFrame),
            },
            // Nothing delivered since the last read: on WGC this is also what a static screen
            // looks like (no dirty region, no new frame), so it is not proof of a dead source.
            None => return Ok(MonitorResult::NoFrame),
        };
        let fp = diff::fingerprint(&img);
        if !diff::gate_passes(bypass, self.prev.as_ref(), &fp, self.diff_threshold) {
            return Ok(MonitorResult::Unchanged);
        }
        self.prev = Some(fp);
        Ok(MonitorResult::Frame(FrameData {
            monitor_index: self.info.index,
            width: img.width(),
            height: img.height(),
            content_hash: diff::content_hash(&img),
            rgba: img.into_raw(),
        }))
    }

    /// Recreates the frame pool at the monitor's current size (forcing WGC to redeliver
    /// a fresh full frame) and polls briefly for it — the static-screen `capture_now`
    /// path (`03 §7b`, D8) and the stall liveness probe (`03 §7k`). Returns `None` if no
    /// frame arrives within the budget (10 polls 50 ms apart).
    fn grab_after_recreate(&self) -> Result<Option<RgbaImage>> {
        let size = self.item.Size()?;
        self.pool.Recreate(
            &self.d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        for _ in 0..10 {
            if let Some(img) = self.grab_latest()? {
                return Ok(Some(img));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(None)
    }

    /// Drains the frame pool to the most recent frame and reads it back to RGBA.
    /// Returns `None` if no frame is available this cycle (e.g. just after start).
    fn grab_latest(&self) -> Result<Option<RgbaImage>> {
        let mut kept = None;
        for _ in 0..16 {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(old) = kept.take() {
                        let _ = drop_frame(old);
                    }
                    kept = Some(frame);
                }
                Err(_) => break,
            }
        }
        if kept.is_none() {
            // Cold start: give the pool a moment to produce the first frame.
            std::thread::sleep(Duration::from_millis(50));
            if let Ok(frame) = self.pool.TryGetNextFrame() {
                kept = Some(frame);
            }
        }
        let Some(frame) = kept else {
            return Ok(None);
        };
        // A "no frame" TryGetNextFrame can hand back a surface-less object; treat a
        // failed Surface() as "nothing this cycle" rather than an error.
        let surface = match frame.Surface() {
            Ok(s) => s,
            Err(_) => {
                let _ = drop_frame(frame);
                return Ok(None);
            }
        };
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        // SAFETY: GetInterface returns the backing D3D11 texture for the surface.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let img = readback(&self.device, &self.context, &texture);
        let _ = drop_frame(frame);
        Ok(Some(img?))
    }
}

/// Closes a capture frame (recycles its pool buffer).
fn drop_frame(frame: windows::Graphics::Capture::Direct3D11CaptureFrame) -> Result<()> {
    frame.Close()?;
    Ok(())
}

fn create_d3d_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // SAFETY: standard hardware D3D11 device creation; BGRA support is required for
    // WGC interop.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((
        device.ok_or_else(|| anyhow::anyhow!("D3D11CreateDevice returned no device"))?,
        context.ok_or_else(|| anyhow::anyhow!("D3D11CreateDevice returned no context"))?,
    ))
}

fn create_winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: wraps the DXGI device as a WinRT IDirect3DDevice for the frame pool.
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    Ok(inspectable.cast()?)
}

/// Copies a GPU texture to a CPU-readable staging texture, maps it, and converts
/// the BGRA8 rows (with stride padding) into a tight RGBA8 [`RgbaImage`].
fn readback(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
) -> Result<RgbaImage> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: fills `desc` from the source texture.
    unsafe { src.GetDesc(&mut desc) };
    let (w, h) = (desc.Width, desc.Height);

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: creates the staging texture and copies + maps it for CPU read.
    let img = unsafe {
        device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.ok_or_else(|| anyhow::anyhow!("no staging texture"))?;
        context.CopyResource(&staging, src);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = (w as usize) * 4;
        let mut rgba = vec![0u8; row_bytes * h as usize];
        for y in 0..h as usize {
            let src_row = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * row_pitch),
                row_bytes,
            );
            let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
            for x in 0..w as usize {
                let s = &src_row[x * 4..x * 4 + 4]; // BGRA
                let d = &mut dst_row[x * 4..x * 4 + 4];
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        }
        context.Unmap(&staging, 0);
        RgbaImage::from_raw(w, h, rgba)
    };

    img.ok_or_else(|| anyhow::anyhow!("rgba buffer did not match {w}x{h}"))
}
