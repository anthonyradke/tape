//! The GPU load for the performance test: a pixel shader drawn over an offscreen 1440p target as
//! fast as the GPU finishes it, on a device at normal priority as a game's would be. Two frames
//! stay queued, so the GPU never waits for this process and the frame rate is what's left of the
//! GPU once tape has had its share. Windows' GPU counters, read over the run, say how busy the 3D
//! engine and the video encoder were and how much of that was tape.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tape_core::perf::LoadResult;
use windows::core::{s, w, Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};

use super::gfx;

const WIDTH: u32 = 2560;
const HEIGHT: u32 = 1440;
/// The frame time the load is sized to when the test starts, about what a demanding game at
/// 144 fps asks of the GPU.
const TARGET_FRAME: Duration = Duration::from_micros(6900);
const MAX_LOOPS: u32 = 1 << 16;
/// Frames queued ahead of the one being waited for.
const IN_FLIGHT: usize = 3;
/// Longest a frame may take before the GPU counts as stuck. Windows resets one after two seconds.
const WAIT_LIMIT: Duration = Duration::from_secs(5);

const SHADER: &str = r#"
cbuffer Work : register(b0) { uint loops; float seed; uint2 pad; };
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 c = float2((id << 1) & 2, id & 2);
    return float4(c * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 p : SV_Position) : SV_Target {
    float2 v = p.xy * 0.001 + seed;
    [loop] for (uint i = 0; i < loops; i++) {
        v = float2(sin(v.x * 1.7 + v.y), cos(v.y * 1.3 - v.x)) + 0.01;
    }
    return float4(v, 0, 1);
}
"#;

#[repr(C)]
struct Work {
    loops: u32,
    seed: f32,
    pad: [u32; 2],
}

fn compile(entry: windows::core::PCSTR, target: windows::core::PCSTR) -> Result<ID3DBlob, String> {
    let (mut code, mut errors) = (None, None);
    unsafe { D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), None, None, None, entry, target, D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &mut code, Some(&mut errors)) }
        .map_err(|e| format!("load shader: {e}"))?;
    code.ok_or_else(|| "load shader: no output".to_string())
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

struct Load {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    work: ID3D11Buffer,
    queries: Vec<ID3D11Query>,
    frame: usize,
}

impl Load {
    fn new() -> Result<Load, String> {
        let outputs = gfx::outputs()?;
        let output = outputs.iter().find(|o| o.is_nvidia()).ok_or("No monitor is connected to an NVIDIA GPU")?;
        let adapter: IDXGIAdapter = output.adapter.cast().map_err(|e| e.to_string())?;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("couldn't create a D3D11 device: {e}"))?;
        let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), context.unwrap());

        let desc = D3D11_TEXTURE2D_DESC {
            Width: WIDTH,
            Height: HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut target = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut target)) }.map_err(|e| format!("load target: {e}"))?;
        let mut view = None;
        unsafe { device.CreateRenderTargetView(&target.unwrap(), None, Some(&mut view)) }.map_err(|e| format!("load target: {e}"))?;

        let (vs, ps) = (compile(s!("vs"), s!("vs_5_0"))?, compile(s!("ps"), s!("ps_5_0"))?);
        let (mut vertex, mut pixel) = (None, None);
        unsafe {
            device.CreateVertexShader(bytes(&vs), None, Some(&mut vertex)).map_err(|e| format!("load shader: {e}"))?;
            device.CreatePixelShader(bytes(&ps), None, Some(&mut pixel)).map_err(|e| format!("load shader: {e}"))?;
        }
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Work>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut work = None;
        unsafe { device.CreateBuffer(&desc, None, Some(&mut work)) }.map_err(|e| format!("load buffer: {e}"))?;
        let mut queries = Vec::new();
        for _ in 0..IN_FLIGHT {
            let mut query = None;
            let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            unsafe { device.CreateQuery(&desc, Some(&mut query)) }.map_err(|e| format!("load query: {e}"))?;
            queries.push(query.unwrap());
        }

        let viewport = D3D11_VIEWPORT { Width: WIDTH as f32, Height: HEIGHT as f32, MaxDepth: 1.0, ..Default::default() };
        unsafe {
            context.OMSetRenderTargets(Some(&[view]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(vertex.as_ref(), None);
            context.PSSetShader(pixel.as_ref(), None);
            context.PSSetConstantBuffers(0, Some(&[work.clone()]));
        }
        Ok(Load { device, context, work: work.unwrap(), queries, frame: 0 })
    }

    /// Queues one frame, after waiting for the one `IN_FLIGHT` frames back.
    fn frame(&mut self, loops: u32) -> Result<(), String> {
        let query = &self.queries[self.frame % IN_FLIGHT];
        if self.frame >= IN_FLIGHT {
            self.wait(query)?;
        }
        let work = Work { loops, seed: (self.frame % 1000) as f32 * 0.001, pad: [0; 2] };
        unsafe {
            self.context.UpdateSubresource(&self.work, 0, None, (&work as *const Work).cast(), 0, 0);
            self.context.Draw(3, 0);
            self.context.End(query);
            self.context.Flush();
        }
        self.frame += 1;
        Ok(())
    }

    /// Waits for every queued frame.
    fn finish(&self) -> Result<(), String> {
        // Asking after a query no frame has ended yet is an error, so the first time there are none.
        for query in self.queries.iter().take(self.frame) {
            self.wait(query)?;
        }
        Ok(())
    }

    /// Frames per second over `time`.
    fn run(&mut self, loops: u32, time: Duration) -> Result<f64, String> {
        self.finish()?;
        let start = (Instant::now(), self.frame);
        while start.0.elapsed() < time {
            self.frame(loops)?;
        }
        self.finish()?;
        let fps = (self.frame - start.1) as f64 / start.0.elapsed().as_secs_f64();
        // Draws on a device that's gone do nothing, and do it very fast.
        self.check_device()?;
        Ok(fps)
    }

    /// A load that takes about `TARGET_FRAME` a frame on this GPU, doubling from a small one and
    /// then scaled to fit.
    fn size(&mut self) -> Result<u32, String> {
        let mut loops = 16;
        loop {
            let fps = self.run(loops, Duration::from_millis(250))?;
            let frame = 1.0 / fps.max(1e-3);
            if frame >= TARGET_FRAME.as_secs_f64() / 2.0 || loops >= MAX_LOOPS {
                return Ok(((loops as f64 * TARGET_FRAME.as_secs_f64() / frame) as u32).clamp(1, MAX_LOOPS));
            }
            loops *= 2;
        }
    }

    /// Waits for the frame `query` ended.
    fn wait(&self, query: &ID3D11Query) -> Result<(), String> {
        let limit = Instant::now() + WAIT_LIMIT;
        loop {
            let mut done = BOOL(0);
            let got = unsafe { self.context.GetData(query, Some((&mut done as *mut BOOL).cast()), size_of::<BOOL>() as u32, 0) };
            if let Err(e) = got {
                self.check_device()?;
                return Err(format!("couldn't tell when a frame was done: {e}"));
            }
            // S_FALSE (still running) is a success code too, and leaves `done` alone.
            if done.as_bool() {
                return Ok(());
            }
            if Instant::now() > limit {
                self.check_device()?;
                return Err(format!("the GPU didn't finish a frame in {} s", WAIT_LIMIT.as_secs()));
            }
            std::thread::yield_now();
        }
    }

    /// An error once the GPU has been reset, which leaves everything on the device dead.
    fn check_device(&self) -> Result<(), String> {
        unsafe { self.device.GetDeviceRemovedReason() }.map_err(|removed| format!("the GPU was reset: {removed}"))
    }
}

/// Windows' "GPU Engine" counters: one instance per process and engine, named like
/// `pid_1234_luid_0x0_0xD1A5_phys_0_eng_3_engtype_VideoEncode`.
struct Counters {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl Counters {
    fn start() -> Option<Counters> {
        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != 0 {
            return None;
        }
        let mut counter = PDH_HCOUNTER::default();
        let path = w!("\\GPU Engine(*)\\Utilization Percentage");
        if unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) } != 0 || unsafe { PdhCollectQueryData(query) } != 0 {
            unsafe { PdhCloseQuery(query) };
            return None;
        }
        Some(Counters { query, counter })
    }

    /// Average use since `start` by instance name.
    fn read(&self) -> Option<Vec<(String, f64)>> {
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let (mut size, mut count) = (0u32, 0u32);
        let first = unsafe { PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None) };
        if first != PDH_MORE_DATA || size == 0 {
            return None;
        }
        // u64s keep the items aligned; the names they point at follow them in the same buffer.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        if unsafe { PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)) } != 0 {
            return None;
        }
        let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
        Some(items.iter().filter_map(|item| Some((unsafe { item.szName.to_string() }.ok()?, unsafe { item.FmtValue.Anonymous.doubleValue }))).collect())
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// The busiest engine of each type, all processes together, and the same for one process alone.
/// Keys are "3D", "VideoEncode" and so on.
fn busiest(instances: &[(String, f64)], pid: Option<u32>) -> HashMap<String, f64> {
    let mut engines: HashMap<(String, String), f64> = HashMap::new();
    for (name, value) in instances {
        let Some((owner, engine)) = name.strip_prefix("pid_").and_then(|rest| rest.split_once("_luid_")) else { continue };
        if pid.is_some_and(|pid| owner.parse::<u32>().ok() != Some(pid)) {
            continue;
        }
        let Some((_, kind)) = engine.rsplit_once("_engtype_") else { continue };
        *engines.entry((engine.to_string(), kind.to_string())).or_default() += value;
    }
    let mut out: HashMap<String, f64> = HashMap::new();
    for ((_, kind), value) in engines {
        let best = out.entry(kind).or_default();
        *best = best.max(value);
    }
    out
}

pub fn run(seconds: f64, loops: Option<u32>, engine_pid: Option<u32>) -> Result<LoadResult, String> {
    super::com_init();
    let mut load = Load::new()?;
    let loops = match loops {
        Some(loops) => loops.clamp(1, MAX_LOOPS),
        None => load.size()?,
    };
    // A moment to get going, kept out of the numbers.
    load.run(loops, Duration::from_millis(500))?;
    let counters = Counters::start();
    let fps = load.run(loops, Duration::from_secs_f64(seconds.clamp(1.0, 60.0)))?;
    let instances = counters.as_ref().and_then(Counters::read);
    let all = instances.as_deref().map(|i| busiest(i, None));
    let tape = instances.as_deref().zip(engine_pid).map(|(i, pid)| busiest(i, Some(pid)));
    let get = |map: &Option<HashMap<String, f64>>, kind: &str| map.as_ref().map(|m| m.get(kind).copied().unwrap_or(0.0));
    Ok(LoadResult {
        fps,
        loops,
        width: WIDTH,
        height: HEIGHT,
        gpu_3d: get(&all, "3D"),
        gpu_encode: get(&all, "VideoEncode"),
        tape_3d: get(&tape, "3D"),
        tape_encode: get(&tape, "VideoEncode"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_are_summed_over_processes_and_the_busiest_of_a_kind_counts() {
        let i = |name: &str, v: f64| (name.to_string(), v);
        let instances = vec![
            i("pid_10_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 70.0),
            i("pid_20_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 20.0),
            i("pid_20_luid_0x0_0xA_phys_0_eng_3_engtype_VideoEncode", 12.0),
            i("pid_20_luid_0x0_0xA_phys_0_eng_4_engtype_VideoEncode", 5.0),
            i("pid_20_luid_0x0_0xA_phys_0_eng_5_engtype_Copy", 1.0),
            i("_Total", 50.0),
        ];
        let all = busiest(&instances, None);
        assert_eq!((all["3D"], all["VideoEncode"]), (90.0, 12.0));
        let tape = busiest(&instances, Some(20));
        assert_eq!((tape["3D"], tape["VideoEncode"]), (20.0, 12.0));
    }
}
