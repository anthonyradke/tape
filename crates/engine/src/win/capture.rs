//! Getting the desktop image into a texture, by either of the two APIs Windows offers.
//! Desktop Duplication is the default: it has the least overhead on a single-GPU desktop and
//! copes with fullscreen games. Windows Graphics Capture is the fallback for setups where
//! duplication is refused.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tape_core::cursor;
use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{E_ACCESSDENIED, POINT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::cursor::Overlay;
use super::gfx::{Gfx, OutputInfo};
use crate::log;
use crate::rotation::Turn;

pub enum CaptureError {
    /// Normal while a UAC prompt or the lock screen is up, the monitor is off or the session is
    /// disconnected. Reopen and keep going; the host doesn't sound the alarm for these.
    Transient(String),
    /// This API isn't going to work here. Worth trying the other one.
    Refused(String),
}

impl CaptureError {
    fn from_api(method: &str, error: windows::core::Error) -> Self {
        let message = format!("{method}: {error}");
        match error.code() {
            E_ACCESSDENIED | DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_SESSION_DISCONNECTED => Self::Transient(message),
            _ => Self::Refused(message),
        }
    }

    pub fn message(&self) -> &str {
        match self {
            CaptureError::Transient(m) | CaptureError::Refused(m) => m,
        }
    }
}

pub trait Capture {
    /// Sample once per output frame. None means the previous conversion still applies.
    fn next(&mut self, timeout_ms: u32) -> Result<Option<ID3D11Texture2D>, CaptureError>;
    fn method(&self) -> &'static str;
    /// How the desktop is turned from the captured image, which the converter undoes.
    fn turn(&self) -> Turn {
        Turn::None
    }
}

/// A reusable texture we can draw the cursor on and pass to the video processor.
#[derive(Default)]
struct Store {
    texture: Option<ID3D11Texture2D>,
    desc: D3D11_TEXTURE2D_DESC,
}

impl Store {
    fn copy(&mut self, gfx: &Gfx, source: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        let same = self.texture.is_some()
            && desc.Width == self.desc.Width
            && desc.Height == self.desc.Height
            && desc.Format == self.desc.Format;
        if !same {
            self.desc = desc;
            self.texture = Some(gfx.create_texture(&target_desc(&desc))?);
        }
        let texture = self.texture.as_ref().unwrap();
        unsafe { gfx.context.CopyResource(texture, source) };
        Ok(texture.clone())
    }
}

fn target_desc(from: &D3D11_TEXTURE2D_DESC) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: from.Width,
        Height: from.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: from.Format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

pub struct Duplication {
    gfx: Gfx,
    duplication: IDXGIOutputDuplication,
    store: Store,
    held: bool,
    overlay: Option<Overlay>,
    pointer_at: POINT,
    pointer_visible: bool,
    shape: Vec<u8>,
    turn: Turn,
}

impl Duplication {
    pub fn open(gfx: &Gfx, output: &OutputInfo, show_cursor: bool) -> Result<Duplication, CaptureError> {
        // DuplicateOutput1 also covers HDR desktops, which plain DuplicateOutput refuses, and hands
        // them over converted to 8-bit. Windows before 1803 only has the plain one.
        let newer = output
            .output
            .cast::<IDXGIOutput5>()
            .and_then(|o| unsafe { o.DuplicateOutput1(&gfx.device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) });
        let duplication = match newer {
            Ok(d) => Ok(d),
            Err(e) if e.code() == E_ACCESSDENIED => Err(e),
            Err(_) => unsafe { output.output.DuplicateOutput(&gfx.device) },
        };
        let duplication = duplication.map_err(|e| {
            if e.code() == E_ACCESSDENIED {
                CaptureError::Transient("Capture is paused by a Windows security prompt or the lock screen".into())
            } else if e.code() == DXGI_ERROR_SESSION_DISCONNECTED {
                CaptureError::Transient("Capture is paused while the session is disconnected".into())
            } else {
                CaptureError::Refused(format!("Desktop Duplication: {e}"))
            }
        })?;
        // A monitor turned to portrait is captured as its panel scans out, landscape, so the
        // converter turns the image and the pointer is placed the same way.
        let rotation = unsafe { duplication.GetDesc() }.Rotation;
        let turn = match rotation {
            DXGI_MODE_ROTATION_ROTATE90 => Turn::Cw90,
            DXGI_MODE_ROTATION_ROTATE180 => Turn::Cw180,
            DXGI_MODE_ROTATION_ROTATE270 => Turn::Cw270,
            _ => Turn::None,
        };
        log!("capture: {} {}x{}, rotated {} degrees", output.id, output.width, output.height, turn.degrees());
        let overlay = if show_cursor {
            // Capture is worth having without a pointer, so this doesn't stop anything.
            Overlay::new(gfx).map_err(|e| log!("pointer overlay: {e}")).ok()
        } else {
            None
        };
        Ok(Duplication {
            gfx: gfx.clone(),
            duplication,
            store: Store::default(),
            held: false,
            overlay,
            pointer_at: POINT::default(),
            pointer_visible: false,
            shape: Vec::new(),
            turn,
        })
    }

    fn release(&mut self) -> windows::core::Result<()> {
        if std::mem::take(&mut self.held) {
            unsafe { self.duplication.ReleaseFrame()? };
        }
        Ok(())
    }

    fn read_pointer(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
        if info.LastMouseUpdateTime != 0 {
            self.pointer_visible = info.PointerPosition.Visible.as_bool();
            self.pointer_at = info.PointerPosition.Position;
        }
        if info.PointerShapeBufferSize == 0 {
            return;
        }
        let Some(overlay) = &mut self.overlay else { return };
        self.shape.resize(info.PointerShapeBufferSize as usize, 0);
        let mut used = 0;
        let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let got = unsafe {
            self.duplication.GetFramePointerShape(
                self.shape.len() as u32,
                self.shape.as_mut_ptr().cast(),
                &mut used,
                &mut shape,
            )
        };
        if got.is_err() {
            return;
        }
        let (w, h, pitch, data) = (shape.Width, shape.Height, shape.Pitch, &self.shape[..used as usize]);
        let image = match DXGI_OUTDUPL_POINTER_SHAPE_TYPE(shape.Type as i32) {
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME => cursor::monochrome(w, h, pitch, data),
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR => cursor::masked(w, h, pitch, data),
            _ => cursor::color(w, h, pitch, data),
        };
        if let Some(image) = image {
            overlay.set_shape(&image);
        }
    }
}

impl Drop for Duplication {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

impl Capture for Duplication {
    fn next(&mut self, timeout_ms: u32) -> Result<Option<ID3D11Texture2D>, CaptureError> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // While we own the frame DXGI can track dirty regions without copying every
        // refresh into the duplication surface. Release just before the next acquire.
        let lost = |e| CaptureError::from_api("Desktop Duplication lost", e);
        self.release().map_err(lost)?;
        match unsafe { self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) => return Err(lost(e)),
        }
        self.held = true;
        let was_visible = self.pointer_visible;
        if self.overlay.is_some() {
            self.read_pointer(&info);
        }
        let pointer_changed = info.LastMouseUpdateTime != 0 && (was_visible || self.pointer_visible);
        if self.store.texture.is_some() && info.LastPresentTime == 0 && !pointer_changed {
            return Ok(None);
        }
        // Even a pointer-only update supplies the clean desktop. Copy it straight
        // into the draw target so a moving or disappearing cursor leaves no trail.
        let Some(resource) = resource else { return Ok(None) };
        let source = resource.cast::<ID3D11Texture2D>().map_err(lost)?;
        let target = self.store.copy(&self.gfx, &source).map_err(CaptureError::Refused)?;
        if let Some(overlay) = self.overlay.as_mut().filter(|o| o.has_shape() && self.pointer_visible) {
            let size = (self.store.desc.Width, self.store.desc.Height);
            let _ = overlay.draw(&self.gfx, &target, self.pointer_at, size, self.turn);
        }
        Ok(Some(target))
    }

    fn method(&self) -> &'static str {
        "Desktop Duplication"
    }

    fn turn(&self) -> Turn {
        self.turn
    }
}

pub struct GraphicsCapture {
    gfx: Gfx,
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    closed: Arc<AtomicBool>,
    store: Store,
}

impl GraphicsCapture {
    pub fn open(gfx: &Gfx, output: &OutputInfo, show_cursor: bool) -> Result<GraphicsCapture, CaptureError> {
        Self::try_open(gfx, output, show_cursor).map_err(|e| CaptureError::from_api("Windows Graphics Capture", e))
    }

    fn try_open(gfx: &Gfx, output: &OutputInfo, show_cursor: bool) -> windows::core::Result<GraphicsCapture> {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_NOTIMPL));
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(output.handle)? };
        let dxgi: IDXGIDevice = gfx.device.cast()?;
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
        let device: IDirect3DDevice = inspectable.cast()?;
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(show_cursor)?;
        // Windows 11 only. On older builds the yellow capture border stays.
        let _ = session.SetIsBorderRequired(false);

        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(GraphicsCapture { gfx: gfx.clone(), device, pool, session, size, closed, store: Store::default() })
    }

    fn take(&mut self) -> Result<Option<ID3D11Texture2D>, CaptureError> {
        let Some(frame) = queued(self.pool.TryGetNextFrame())? else { return Ok(None) };
        // The pool has two slots. If both are ready, only copy the newer one.
        let frame = queued(self.pool.TryGetNextFrame())?.unwrap_or(frame);
        let failed = |e| CaptureError::from_api("Windows Graphics Capture", e);
        let surface = frame.Surface().map_err(failed)?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(failed)?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(failed)?;
        let target = self.store.copy(&self.gfx, &texture).map_err(CaptureError::Refused)?;
        let size = frame.ContentSize().map_err(failed)?;
        if size.Width != self.size.Width || size.Height != self.size.Height {
            self.size = size;
            self.pool
                .Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)
                .map_err(failed)?;
        }
        Ok(Some(target))
    }
}

// The WinRT projection represents a successful call returning a null interface as an empty
// error. Only that means the frame pool is idle. A failing HRESULT needs capture recovery.
fn queued(frame: windows::core::Result<Direct3D11CaptureFrame>) -> Result<Option<Direct3D11CaptureFrame>, CaptureError> {
    match frame {
        Ok(frame) => Ok(Some(frame)),
        Err(e) if e.code().is_ok() => Ok(None),
        Err(e) => Err(CaptureError::from_api("Windows Graphics Capture", e)),
    }
}

impl Drop for GraphicsCapture {
    /// Close stops capture and frees the pool's buffers now, rather than whenever the last
    /// reference goes, which WinRT's side can hold on to, keeping the capture border up.
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Capture for GraphicsCapture {
    fn next(&mut self, _timeout_ms: u32) -> Result<Option<ID3D11Texture2D>, CaptureError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(CaptureError::Transient("Windows Graphics Capture: monitor went away".into()));
        }
        self.take()
    }

    fn method(&self) -> &'static str {
        "Windows Graphics Capture"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Error;
    use windows::Win32::Foundation::E_FAIL;

    #[test]
    fn empty_frame_pool_and_failed_capture_are_different() {
        assert!(matches!(queued(Err(Error::empty())), Ok(None)));
        assert!(matches!(queued(Err(Error::from_hresult(E_FAIL))), Err(CaptureError::Refused(_))));
        for reason in [E_ACCESSDENIED, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_ACCESS_LOST] {
            assert!(matches!(queued(Err(Error::from_hresult(reason))), Err(CaptureError::Transient(_))));
        }
    }
}
