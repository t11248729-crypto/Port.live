//! Combines FidelityFX's reactive (`resources[4]`) and transparency /
//! composition (`resources[5]`) masks into a single `DXGI_FORMAT_R8_UNORM`
//! mask texture for DLSS's `DLSS.Input.Bias.Current.Color.Mask` parameter.
//!
//! The two inputs have different meanings in FidelityFX (reactive marks
//! particles and fast-changing pixels; transparency/composition marks glass and
//! reflective surfaces), so each is scaled by a tunable weight
//! (`PORT_DLSS_REACTIVE_WEIGHT`, default `1.0`; `PORT_DLSS_TC_WEIGHT`, default
//! `0.7`) and merged as `max(saturate(reactive * w_r), saturate(tc * w_tc))`
//! in one compute dispatch at render resolution.
//!
//! `PORT_DLSS_MASK=0` disables the pass for A/B comparison.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::ffx;
use crate::host::HostList;
use crate::object::This;

const BLOCK: u32 = 8;
/// 3 descriptors per pass (`t0` reactive, `t1` transparency/composition, `u0` output), 32 in flight.
const SLOTS_PER_PASS: u32 = 3;
const VIEWS: u32 = SLOTS_PER_PASS * 32;
const COMPUTE_READ_STATE: u32 = 0x40;

const DEFAULT_REACTIVE_WEIGHT: f32 = 1.0;
const DEFAULT_TC_WEIGHT: f32 = 0.7;

const SOURCE: &str = r#"
Texture2D<float4> reactive : register(t0);
Texture2D<float4> transparency : register(t1);
RWTexture2D<float> combined : register(u0);
SamplerState linear_clamp : register(s0);
cbuffer Params : register(b0) {
    uint width;
    uint height;
    uint has_reactive;
    uint has_tc;
    float reactive_weight;
    float tc_weight;
};
[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= width || tid.y >= height) {
        return;
    }
    float2 uv = (float2(tid.xy) + 0.5) / float2(width, height);
    float r = (has_reactive != 0u) ? saturate(reactive.SampleLevel(linear_clamp, uv, 0).r * reactive_weight) : 0.0;
    float tc = (has_tc != 0u) ? saturate(transparency.SampleLevel(linear_clamp, uv, 0).r * tc_weight) : 0.0;
    combined[tid.xy] = max(r, tc);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Config {
    width: u32,
    height: u32,
    has_reactive: u32,
    has_tc: u32,
    reactive_weight: f32,
    tc_weight: f32,
}

const CONSTANTS: u32 = (size_of::<Config>() / 4) as u32;
const _: () = assert!(CONSTANTS == 6);

fn parse_enabled(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
    })
}

fn parse_weight(value: Option<&str>, default: f32) -> f32 {
    value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && (0.0..=4.0).contains(v))
        .unwrap_or(default)
}

/// Whether combining and passing `DLSS.Input.Bias.Current.Color.Mask` is enabled (`PORT_DLSS_MASK`, on by default).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_enabled(std::env::var("PORT_DLSS_MASK").ok().as_deref()))
}

fn weights() -> (f32, f32) {
    static WEIGHTS: OnceLock<(f32, f32)> = OnceLock::new();
    *WEIGHTS.get_or_init(|| {
        (
            parse_weight(std::env::var("PORT_DLSS_REACTIVE_WEIGHT").ok().as_deref(), DEFAULT_REACTIVE_WEIGHT),
            parse_weight(std::env::var("PORT_DLSS_TC_WEIGHT").ok().as_deref(), DEFAULT_TC_WEIGHT),
        )
    })
}

static GIVEN_UP: OnceLock<String> = OnceLock::new();
static PASSES: AtomicU64 = AtomicU64::new(0);
static MADE: AtomicU64 = AtomicU64::new(0);
static REACTIVE_SEEN: AtomicBool = AtomicBool::new(false);
static TC_SEEN: AtomicBool = AtomicBool::new(false);

fn give_up(why: String) {
    if GIVEN_UP.set(why.clone()).is_ok() {
        tracing::warn!("DLSS mask: given up for the run; BiasCurrentColorMask is not used: {why}");
    }
}

struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    pipeline: OnceLock<Option<ID3D12PipelineState>>,
    target: Mutex<Option<ID3D12Resource>>,
}

// SAFETY: D3D12 objects are free-threaded; `target` is guarded by a mutex.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        Pass::new(device)
            .map_err(|e| give_up(format!("its heap or root signature ({e})")))
            .ok()
    })
    .as_ref()
}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let range = |kind, count, reg, at| D3D12_DESCRIPTOR_RANGE {
            RangeType: kind,
            NumDescriptors: count,
            BaseShaderRegister: reg,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: at,
        };
        // t0..t1 (reactive, transparency/composition), then u0 (combined mask).
        let ranges = [
            range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 2, 0, 0),
            range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 2),
        ];
        let params = [
            crate::host::root_param_constants(0, CONSTANTS),
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: ranges.len() as u32,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: descriptions point at live arrays through the call; plain heap creation.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            Ok(Pass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                root,
                pipeline: OnceLock::new(),
                target: Mutex::new(None),
            })
        }
    }

    fn pipeline(&self, device: &ID3D12Device) -> Option<&ID3D12PipelineState> {
        self.pipeline
            .get_or_init(|| {
                let code = match crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1")) {
                    Ok(code) => code,
                    Err(e) => {
                        give_up(format!("compiling the mask combine shader ({e})"));
                        return None;
                    }
                };
                // SAFETY: live bytecode and root signature through the call.
                let pso = unsafe {
                    device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&self.root),
                        CS: D3D12_SHADER_BYTECODE {
                            pShaderBytecode: code.as_ptr().cast(),
                            BytecodeLength: code.len(),
                        },
                        ..Default::default()
                    })
                };
                match pso {
                    Ok(pso) => Some(pso),
                    Err(e) => {
                        give_up(format!("creating the mask combine pipeline ({e})"));
                        None
                    }
                }
            })
            .as_ref()
    }

    fn target(&self, device: &ID3D12Device, width: u32, height: u32) -> Option<ID3D12Resource> {
        if width == 0 || height == 0 {
            return None;
        }
        let mut slot = self.target.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = slot.as_ref() {
            // SAFETY: live D3D12 resource.
            let d = unsafe { t.GetDesc() };
            if d.Width as u32 == width && d.Height == height {
                return Some(t.clone());
            }
        }
        if !r8_unorm_uav_usable(device) {
            give_up("DXGI_FORMAT_R8_UNORM does not support typed UAV store on this device".to_owned());
            return None;
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain texture creation in COMMON layout.
        let result = unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
        };
        let made = match (result, made) {
            (Ok(()), Some(t)) => t,
            (result, _) => {
                give_up(format!("creating R8_UNORM bias mask {width}x{height} ({result:?})"));
                return None;
            }
        };
        crate::hostmem::committed(crate::hostmem::Pool::Sharpen, &heap, &made);
        MADE.fetch_add(1, Relaxed);
        let (w_r, w_tc) = weights();
        tracing::info!(
            size = format_args!("{width}x{height}"),
            reactive_weight = w_r,
            transparency_weight = w_tc,
            "DLSS mask: R8_UNORM bias-current-color mask texture made"
        );
        *slot = Some(made.clone());
        Some(made)
    }
}

fn r8_unorm_uav_usable(device: &ID3D12Device) -> bool {
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: DXGI_FORMAT_R8_UNORM,
        ..Default::default()
    };
    // SAFETY: plain query into our own struct.
    let ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            size_of_val(&support) as u32,
        )
    };
    ok.is_ok()
        && support.Support1.0 & D3D12_FORMAT_SUPPORT1_SHADER_SAMPLE.0 != 0
        && support.Support1.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0 != 0
        && support.Support2.0 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE.0 != 0
}

fn srv_format_for_typeless(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match format {
        DXGI_FORMAT_R8_TYPELESS => DXGI_FORMAT_R8_UNORM,
        DXGI_FORMAT_R8G8_TYPELESS => DXGI_FORMAT_R8G8_UNORM,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R16_TYPELESS => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_UNORM,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        other => other,
    }
}

fn srv_desc(title_res: This, host: Option<&ID3D12Resource>) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let format = match (title_res.is_null(), host) {
        (false, Some(res)) => crate::resource::view_format(title_res)
            .map(|f| DXGI_FORMAT(f as i32))
            .unwrap_or_else(|| {
                // SAFETY: live D3D12 resource.
                srv_format_for_typeless(unsafe { res.GetDesc() }.Format)
            }),
        _ => DXGI_FORMAT_R8_UNORM,
    };
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                ..Default::default()
            },
        },
    }
}

/// Combines FidelityFX's `reactive` and `transparency` masks into a render-resolution
/// `R8_UNORM` mask texture in `SHADER_RESOURCE` layout for DLSS `BiasCurrentColorMask`.
///
/// Returns `None` when disabled, when neither input has a host copy, or if setup failed.
/// When `Some(mask)` is returned, the caller must call [`finish`] after `ngx.evaluate` to
/// transition `mask` back to `LAYOUT_COMMON`.
pub(crate) fn prepare(
    list: &HostList,
    reactive: This,
    reactive_state: u32,
    tc: This,
    tc_state: u32,
    render: [u32; 2],
) -> Option<ID3D12Resource> {
    if !enabled() || GIVEN_UP.get().is_some() {
        return None;
    }
    let mask_inputs = [(reactive, reactive_state), (tc, tc_state)];
    let moved: Vec<(This, u32, u32)> = mask_inputs
        .into_iter()
        .filter(|&(res, _)| !res.is_null() && crate::resource::host_side(res).is_some())
        .filter(|&(_, state)| state & ffx::STATE_COMPUTE_READ == 0)
        .map(|(res, state)| (res, crate::fsr::legacy_state(state), COMPUTE_READ_STATE))
        .collect();
    for &(res, from, to) in &moved {
        crate::barriers::title_transition(list, res as usize, u32::MAX, from, to);
    }

    let r_host = crate::dlss::input_resource(list, reactive).cloned();
    let tc_host = crate::dlss::input_resource(list, tc).cloned();

    let combined = if r_host.is_some() || tc_host.is_some() {
        if r_host.is_some() {
            REACTIVE_SEEN.store(true, Relaxed);
        }
        if tc_host.is_some() {
            TC_SEEN.store(true, Relaxed);
        }
        dispatch_combine(list, reactive, r_host.as_ref(), tc, tc_host.as_ref(), render)
    } else {
        None
    };

    for &(res, from, to) in &moved {
        crate::barriers::title_transition(list, res as usize, u32::MAX, to, from);
    }
    combined
}

fn dispatch_combine(
    list: &HostList,
    reactive_title: This,
    reactive_host: Option<&ID3D12Resource>,
    tc_title: This,
    tc_host: Option<&ID3D12Resource>,
    render: [u32; 2],
) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    let pass = pass(&host.device)?;
    let pipeline = pass.pipeline(&host.device)?;
    let target = pass.target(&host.device, render[0], render[1])?;

    let (w_r, w_tc) = weights();
    let constants = Config {
        width: render[0],
        height: render[1],
        has_reactive: u32::from(reactive_host.is_some()),
        has_tc: u32::from(tc_host.is_some()),
        reactive_weight: w_r,
        tc_weight: w_tc,
    };

    let slot = pass.next.fetch_add(1, Relaxed) % (VIEWS / SLOTS_PER_PASS) * SLOTS_PER_PASS;
    let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: pass.cpu + ((slot + at) * pass.step) as usize,
    };
    let r_srv = srv_desc(reactive_title, reactive_host);
    let tc_srv = srv_desc(tc_title, tc_host);
    let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R8_UNORM,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_UAV {
                MipSlice: 0,
                PlaneSlice: 0,
            },
        },
    };
    let [to_uav, to_srv, _] = crate::barriers::compute_to_srv(&target);

    crate::cardzones::own(list, "layer: DLSS bias mask combine");
    #[cfg(feature = "diagnostics")]
    list.note_op(|| "DLSS mask combine (ours): reactive + transparency/composition -> R8_UNORM".to_owned());

    let l = &list.list;
    // SAFETY: open host list, valid descriptors in our ring heap, live resources/root/PSO.
    unsafe {
        host.device.CreateShaderResourceView(reactive_host, Some(&r_srv), cpu(0));
        crate::shows::wrote(cpu(0), reactive_host, "as DLSS mask combine reactive input");
        host.device.CreateShaderResourceView(tc_host, Some(&tc_srv), cpu(1));
        crate::shows::wrote(cpu(1), tc_host, "as DLSS mask combine transparency input");
        host.device
            .CreateUnorderedAccessView(&target, None::<&ID3D12Resource>, Some(&uav), cpu(2));
        crate::shows::wrote(cpu(2), Some(&target), "as DLSS combined bias mask output");

        crate::barriers::record_textures(l, &[to_uav]);
        l.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        l.SetComputeRootSignature(&pass.root);
        l.SetPipelineState(pipeline);
        l.SetComputeRoot32BitConstants(0, CONSTANTS, (&raw const constants).cast(), 0);
        l.SetComputeRootDescriptorTable(
            1,
            D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            },
        );
        l.Dispatch(render[0].div_ceil(BLOCK), render[1].div_ceil(BLOCK), 1);
        crate::barriers::record_textures(l, &[to_srv]);
    }
    list.keep(&target);
    PASSES.fetch_add(1, Relaxed);
    Some(target)
}

/// Transitions `mask` from `SHADER_RESOURCE` back to `LAYOUT_COMMON` after `ngx.evaluate`.
pub(crate) fn finish(list: &HostList, mask: &ID3D12Resource) {
    let [_, _, to_common] = crate::barriers::compute_to_srv(mask);
    crate::barriers::record_textures(&list.list, &[to_common]);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    let passes = PASSES.swap(0, Relaxed);
    if passes == 0 && GIVEN_UP.get().is_none() {
        return;
    }
    let (w_r, w_tc) = weights();
    tracing::debug!(
        "  DLSS bias mask per frame: {:.2} passes (reactive seen: {}, transparency seen: {}, weights {:.2}/{:.2}); \
         since the start {} textures made{}",
        passes as f64 / frames,
        REACTIVE_SEEN.load(Relaxed),
        TC_SEEN.load(Relaxed),
        w_r,
        w_tc,
        MADE.load(Relaxed),
        GIVEN_UP.get().map_or(String::new(), |why| format!("; given up: {why}")),
    );
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_REACTIVE_WEIGHT, DEFAULT_TC_WEIGHT, parse_enabled, parse_weight, srv_format_for_typeless,
    };
    use windows::Win32::Graphics::Dxgi::Common::*;

    #[test]
    fn enabled_flag_defaults_on_and_respects_disable_values() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some("on")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("FALSE")));
    }

    #[test]
    fn weights_parse_within_bounds_or_fall_back() {
        assert_eq!(parse_weight(None, DEFAULT_REACTIVE_WEIGHT), 1.0);
        assert_eq!(parse_weight(Some("0.5"), DEFAULT_TC_WEIGHT), 0.5);
        assert_eq!(parse_weight(Some("2.0"), DEFAULT_TC_WEIGHT), 2.0);
        assert_eq!(parse_weight(Some("-1.0"), DEFAULT_TC_WEIGHT), DEFAULT_TC_WEIGHT);
        assert_eq!(parse_weight(Some("9.0"), DEFAULT_TC_WEIGHT), DEFAULT_TC_WEIGHT);
        assert_eq!(parse_weight(Some("nan"), DEFAULT_TC_WEIGHT), DEFAULT_TC_WEIGHT);
    }

    #[test]
    fn typeless_mask_formats_resolve_for_srv() {
        assert_eq!(srv_format_for_typeless(DXGI_FORMAT_R8_TYPELESS), DXGI_FORMAT_R8_UNORM);
        assert_eq!(
            srv_format_for_typeless(DXGI_FORMAT_R8G8B8A8_TYPELESS),
            DXGI_FORMAT_R8G8B8A8_UNORM
        );
        assert_eq!(srv_format_for_typeless(DXGI_FORMAT_R8_UNORM), DXGI_FORMAT_R8_UNORM);
    }
}
