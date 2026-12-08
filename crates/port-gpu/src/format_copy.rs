//! Format-converting GPU copies for stand-in render/UAV target formats
//! (`crate::resource::target_format`: `B5G5R5A1_UNORM`, `B4G4R4A4_UNORM`,
//! and `R9G9B9E5_SHAREDEXP` backed by `R8G8B8A8_UNORM` or
//! `R16G16B16A16_FLOAT`).
//!
//! When a GPU refuses render-target/UAV creation for those formats, copies
//! between a stand-in target and a native-format texture or upload footprint
//! cannot run via raw `CopyResource` / `CopyTextureRegion` /
//! `ResolveSubresource`. Instead of skipping those copies (leaving stale
//! texels), this module converts the texels via a small compute shader into a
//! 256-byte-pitched staging `uav_buffer` and copies into the destination
//! subresource via `CopyTextureRegion`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, Once, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::host::{Host, HostList, root_param_constants, transition};
use crate::hostmem::Pool;
use crate::list::CopyLocation;
use crate::object::This;

const SOURCE: &str = r#"
Texture2DArray<float4> src2da : register(t0);
Texture3D<float4> src3d : register(t1);
Texture2DMS<float4> src2dms : register(t2);
ByteAddressBuffer src_buf : register(t3);
RWByteAddressBuffer dst_buf : register(u0);

cbuffer Params : register(b0) {
    uint src_kind;         // 0 = 2D/2DArray, 1 = 3D, 2 = 2DMS, 3 = Raw buffer
    uint src_x;            // texel x or byte offset in src_buf
    uint src_y;            // texel y or src_row_pitch for buffer
    uint src_z;            // array slice / depth start
    uint width;
    uint height;
    uint depth;
    uint dst_row_pitch;
    uint src_mip;
    uint sample_count;
    uint dst_fmt;          // 28 RGBA8, 10 RGBA16F, 86 B5G5R5A1, 115 B4G4R4A4, 67 R9G9B9E5
    uint src_fmt;          // used when src_kind == 3
    uint src_bytes_per_px; // 2, 4, or 8 for src_kind == 3
    uint dst_bytes_per_px; // 2, 4, or 8
};

uint load_u16(uint byte_at) {
    uint w0 = src_buf.Load(byte_at & ~3u);
    uint shift = (byte_at & 3u) * 8u;
    uint lo = w0 >> shift;
    uint hi = ((byte_at & 3u) == 3u) ? (src_buf.Load((byte_at & ~3u) + 4u) << 8u) : 0u;
    return (lo | hi) & 0xffffu;
}

uint load_u32(uint byte_at) {
    uint shift = (byte_at & 3u) * 8u;
    uint w0 = src_buf.Load(byte_at & ~3u);
    if (shift == 0u) return w0;
    uint w1 = src_buf.Load((byte_at & ~3u) + 4u);
    return (w0 >> shift) | (w1 << (32u - shift));
}

float4 decode_buffer(uint x, uint y) {
    uint byte_at = src_x + y * src_y + x * src_bytes_per_px;
    if (src_fmt == 86u) {
        uint p = load_u16(byte_at);
        uint b = p & 0x1fu;
        uint g = (p >> 5) & 0x1fu;
        uint r = (p >> 10) & 0x1fu;
        uint a = (p >> 15) & 1u;
        return float4(float3(r, g, b) / 31.0, float(a));
    }
    if (src_fmt == 115u) {
        uint p = load_u16(byte_at);
        uint b = p & 0xfu;
        uint g = (p >> 4) & 0xfu;
        uint r = (p >> 8) & 0xfu;
        uint a = (p >> 12) & 0xfu;
        return float4(r, g, b, a) / 15.0;
    }
    if (src_fmt == 67u) {
        uint u = load_u32(byte_at);
        float scale = ldexp(1.0, (int)((u >> 27) & 0x1fu) - 24);
        return float4(
            float(u & 0x1ffu) * scale,
            float((u >> 9) & 0x1ffu) * scale,
            float((u >> 18) & 0x1ffu) * scale,
            1.0
        );
    }
    if (src_fmt == 10u) {
        uint lo = load_u32(byte_at);
        uint hi = load_u32(byte_at + 4u);
        return float4(
            f16tof32(lo & 0xffffu),
            f16tof32(lo >> 16),
            f16tof32(hi & 0xffffu),
            f16tof32(hi >> 16)
        );
    }
    uint rgba = load_u32(byte_at);
    return float4(
        float(rgba & 0xffu),
        float((rgba >> 8) & 0xffu),
        float((rgba >> 16) & 0xffu),
        float((rgba >> 24) & 0xffu)
    ) / 255.0;
}

float4 read_texel(uint x, uint y, uint z) {
    if (src_kind == 3u) {
        return decode_buffer(x, y);
    }
    int sx = int(src_x + x);
    int sy = int(src_y + y);
    if (src_kind == 1u) {
        return src3d.Load(int4(sx, sy, int(src_z + z), int(src_mip)));
    }
    if (src_kind == 2u) {
        uint n = max(sample_count, 1u);
        float4 sum = float4(0.0, 0.0, 0.0, 0.0);
        for (uint s = 0u; s < n; ++s) {
            sum += src2dms.Load(int2(sx, sy), s);
        }
        return sum / float(n);
    }
    return src2da.Load(int4(sx, sy, int(src_z + z), int(src_mip)));
}

uint encode_u16(float4 c) {
    if (dst_fmt == 86u) {
        uint r = (uint)round(saturate(c.r) * 31.0);
        uint g = (uint)round(saturate(c.g) * 31.0);
        uint b = (uint)round(saturate(c.b) * 31.0);
        uint a = c.a >= 0.5 ? 1u : 0u;
        return b | (g << 5) | (r << 10) | (a << 15);
    }
    uint4 q = (uint4)round(saturate(c) * 15.0);
    return q.b | (q.g << 4) | (q.r << 8) | (q.a << 12);
}

uint encode_999e5(float4 c) {
    float3 v = clamp(c.rgb, 0.0, 65408.0);
    float maxc = max(v.r, max(v.g, v.b));
    int exp_unbiased = max(-16, (int)floor(log2(max(maxc, 1e-30))));
    int exp_shared = clamp(exp_unbiased + 16, 0, 31);
    float denom = ldexp(1.0, exp_shared - 24);
    int maxm = (int)floor(maxc / denom + 0.5);
    if (maxm == 512 && exp_shared < 31) {
        denom *= 2.0;
        exp_shared += 1;
    }
    uint3 rgbm = min((uint3)floor(v / denom + 0.5), 511u);
    return rgbm.r | (rgbm.g << 9) | (rgbm.b << 18) | ((uint)exp_shared << 27);
}

[numthreads(8, 8, 1)]
void main(uint3 dtid : SV_DispatchThreadID) {
    uint y = dtid.y;
    uint z = dtid.z;
    if (y >= height || z >= depth) return;
    uint row_base = (z * height + y) * dst_row_pitch;

    if (dst_bytes_per_px == 2u) {
        uint x0 = dtid.x * 2u;
        if (x0 >= width) return;
        uint p0 = encode_u16(read_texel(x0, y, z));
        uint p1 = (x0 + 1u < width) ? encode_u16(read_texel(x0 + 1u, y, z)) : 0u;
        dst_buf.Store(row_base + dtid.x * 4u, p0 | (p1 << 16));
        return;
    }

    uint x = dtid.x;
    if (x >= width) return;
    float4 c = read_texel(x, y, z);
    if (dst_fmt == 10u) {
        uint lo = f32tof16(c.r) | (f32tof16(c.g) << 16);
        uint hi = f32tof16(c.b) | (f32tof16(c.a) << 16);
        dst_buf.Store2(row_base + x * 8u, uint2(lo, hi));
    } else if (dst_fmt == 67u) {
        dst_buf.Store(row_base + x * 4u, encode_999e5(c));
    } else {
        uint4 q = (uint4)round(saturate(c) * 255.0);
        dst_buf.Store(row_base + x * 4u, q.r | (q.g << 8) | (q.b << 16) | (q.a << 24));
    }
}
"#;

const DESCRIPTORS_PER_COPY: u32 = 5;
const SLOTS: u32 = 64;
const CONSTANTS: u32 = 14;

struct Pass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

static PASS: OnceLock<Option<Pass>> = OnceLock::new();
static INIT_LOCK: Mutex<()> = Mutex::new(());

fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
    if let Some(p) = PASS.get() {
        return p.as_ref();
    }
    let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    PASS.get_or_init(|| match build_pass(device) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!("format_copy: failed to initialise conversion pipeline ({e})");
            None
        }
    })
    .as_ref()
}

fn descriptor_range(
    kind: D3D12_DESCRIPTOR_RANGE_TYPE,
    count: u32,
    shader_register: u32,
    offset: u32,
) -> D3D12_DESCRIPTOR_RANGE {
    D3D12_DESCRIPTOR_RANGE {
        RangeType: kind,
        NumDescriptors: count,
        BaseShaderRegister: shader_register,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: offset,
    }
}

fn build_pass(device: &ID3D12Device) -> Result<Pass, String> {
    let ranges = [
        descriptor_range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 4, 0, 0),
        descriptor_range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 4),
    ];
    let params = [
        root_param_constants(0, CONSTANTS),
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
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    let code = crate::host::compile(
        SOURCE,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .map_err(|e| format!("shader compile: {e}"))?;
    let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    // SAFETY: local descriptors and bytecode remain alive through each D3D12 call.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
            .map_err(|e| format!("root signature serialize: {e}"))?;
        let blob = blob.ok_or_else(|| "empty root signature blob".to_owned())?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let root: ID3D12RootSignature = device
            .CreateRootSignature(0, bytes)
            .map_err(|e| format!("create root signature: {e}"))?;
        let pipeline: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .map_err(|e| format!("create compute pso: {e}"))?;
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: SLOTS * DESCRIPTORS_PER_COPY,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .map_err(|e| format!("create descriptor heap: {e}"))?;
        Ok(Pass {
            cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
            gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
            step: device.GetDescriptorHandleIncrementSize(kind),
            views,
            next: AtomicU32::new(0),
            root,
            pipeline,
        })
    }
}

fn srv_format(host_fmt: DXGI_FORMAT, title_fmt: u32) -> DXGI_FORMAT {
    match host_fmt.0 {
        27 => DXGI_FORMAT_R8G8B8A8_UNORM,
        9 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        90 => DXGI_FORMAT_B8G8R8A8_UNORM,
        0 if matches!(title_fmt, 86 | 115 | 67 | 28 | 10) => DXGI_FORMAT(title_fmt as i32),
        _ => host_fmt,
    }
}

fn format_bytes_per_pixel(fmt: u32) -> Option<u32> {
    match fmt {
        86 | 115 => Some(2),
        28 | 67 => Some(4),
        10 => Some(8),
        _ => None,
    }
}

fn mip_extent(base: u64, mip: u32) -> u32 {
    (base >> mip).max(1) as u32
}

enum SourceBinding<'a> {
    Tex2DArray { res: &'a ID3D12Resource, fmt: DXGI_FORMAT, mip: u32, first_slice: u32 },
    Tex3D { res: &'a ID3D12Resource, fmt: DXGI_FORMAT, mip: u32 },
    Tex2DMS { res: &'a ID3D12Resource, fmt: DXGI_FORMAT, samples: u32 },
    Buffer { res: &'a ID3D12Resource, word_offset: u32, num_words: u32 },
}

fn write_descriptors(device: &ID3D12Device, pass: &Pass, src: &SourceBinding<'_>, dst_buf: &ID3D12Resource, dst_bytes: u64) -> D3D12_GPU_DESCRIPTOR_HANDLE {
    let slot = pass.next.fetch_add(1, Ordering::Relaxed) % SLOTS;
    let base_idx = slot * DESCRIPTORS_PER_COPY;
    let cpu_at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: pass.cpu + ((base_idx + i) * pass.step) as usize,
    };

    let null_2da = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                MipLevels: 1,
                ArraySize: 1,
                ..Default::default()
            },
        },
    };
    let null_3d = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE3D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture3D: D3D12_TEX3D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    let null_2dms = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DMS,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DMS: D3D12_TEX2DMS_SRV::default(),
        },
    };
    let null_buf = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: 0,
                NumElements: 1,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };

    // SAFETY: descriptor heap slots are valid for the lifetime of this command list.
    unsafe {
        device.CreateShaderResourceView(None, Some(&null_2da), cpu_at(0));
        device.CreateShaderResourceView(None, Some(&null_3d), cpu_at(1));
        device.CreateShaderResourceView(None, Some(&null_2dms), cpu_at(2));
        device.CreateShaderResourceView(None, Some(&null_buf), cpu_at(3));

        match *src {
            SourceBinding::Tex2DArray { res, fmt, mip, first_slice } => {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                            MostDetailedMip: mip,
                            MipLevels: 1,
                            FirstArraySlice: first_slice,
                            ArraySize: 1,
                            PlaneSlice: 0,
                            ResourceMinLODClamp: 0.0,
                        },
                    },
                };
                device.CreateShaderResourceView(res, Some(&desc), cpu_at(0));
            }
            SourceBinding::Tex3D { res, fmt, mip } => {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE3D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture3D: D3D12_TEX3D_SRV {
                            MostDetailedMip: mip,
                            MipLevels: 1,
                            ResourceMinLODClamp: 0.0,
                        },
                    },
                };
                device.CreateShaderResourceView(res, Some(&desc), cpu_at(1));
            }
            SourceBinding::Tex2DMS { res, fmt, .. } => {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DMS,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2DMS: D3D12_TEX2DMS_SRV::default(),
                    },
                };
                device.CreateShaderResourceView(res, Some(&desc), cpu_at(2));
            }
            SourceBinding::Buffer { res, word_offset, num_words } => {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: u64::from(word_offset),
                            NumElements: num_words.max(1),
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                device.CreateShaderResourceView(res, Some(&desc), cpu_at(3));
            }
        }

        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: dst_bytes.div_ceil(4).max(1) as u32,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        device.CreateUnorderedAccessView(dst_buf, None, Some(&uav), cpu_at(4));
    }

    D3D12_GPU_DESCRIPTOR_HANDLE {
        ptr: pass.gpu + u64::from(base_idx * pass.step),
    }
}

fn converted_banner(dst: This, src: This) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::info!(
            ?dst,
            ?src,
            "copies: converting between a stand-in target and title-format texels via compute shader"
        );
    });
}

fn dispatch_to_staging(
    host: &Host,
    list: &HostList,
    src_bind: &SourceBinding<'_>,
    src_coords: [u32; 3],
    extent: [u32; 3],
    dst_copy_fmt: DXGI_FORMAT,
    src_fmt_code: u32,
    src_bpp: u32,
) -> Option<(ID3D12Resource, u32)> {
    let pass = pass(&host.device)?;
    let dst_fmt_code = dst_copy_fmt.0 as u32;
    let dst_bpp = format_bytes_per_pixel(dst_fmt_code)?;
    let [w, h, d] = extent;
    if w == 0 || h == 0 || d == 0 {
        return None;
    }
    let dst_row_pitch = (w * dst_bpp).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let total_bytes = u64::from(dst_row_pitch) * u64::from(h) * u64::from(d);
    let dst_buf = host.uav_buffer(Pool::Bind, total_bytes)?;
    list.keep(&dst_buf);

    let (src_kind, src_mip, sample_count, src_z) = match *src_bind {
        SourceBinding::Tex2DArray { mip, .. } => (0u32, mip, 1u32, 0u32),
        SourceBinding::Tex3D { mip, .. } => (1u32, mip, 1u32, src_coords[2]),
        SourceBinding::Tex2DMS { samples, .. } => (2u32, 0u32, samples, 0u32),
        SourceBinding::Buffer { .. } => (3u32, 0u32, 1u32, 0u32),
    };

    let table = write_descriptors(&host.device, pass, src_bind, &dst_buf, total_bytes);
    let constants: [u32; CONSTANTS as usize] = [
        src_kind,
        src_coords[0],
        src_coords[1],
        src_z,
        w,
        h,
        d,
        dst_row_pitch,
        src_mip,
        sample_count,
        dst_fmt_code,
        src_fmt_code,
        src_bpp,
        dst_bpp,
    ];

    let gx = if dst_bpp == 2 { w.div_ceil(2) } else { w }.div_ceil(8);
    let gy = h.div_ceil(8);
    let gz = d;

    // SAFETY: live heap, root signature, pipeline, and UAV buffer held on `list`.
    unsafe {
        list.list.ResourceBarrier(&[transition(
            &dst_buf,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
        list.list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        list.list.SetComputeRootSignature(&pass.root);
        list.list.SetPipelineState(&pass.pipeline);
        list.list.SetComputeRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table);
        list.list.Dispatch(gx, gy, gz);
        list.list.ResourceBarrier(&[transition(
            &dst_buf,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
    }
    Some((dst_buf, dst_row_pitch))
}

fn bracket_src_for_srv(
    list: &HostList,
    src_res: This,
    src: &ID3D12Resource,
    src_copy: &std::sync::Arc<crate::resource::HostTexture>,
    sub: u32,
    fallback_layout: u32,
    legacy_before: D3D12_RESOURCE_STATES,
) -> Option<(bool, Option<[crate::barriers::Texture; 2]>)> {
    let _ = src_res;
    if src_copy.rest().is_some() {
        // SAFETY: layer-owned texture starts in `legacy_before`.
        unsafe {
            list.list.ResourceBarrier(&[transition(
                src,
                legacy_before,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
        }
        return Some((true, None));
    }
    let layout = list.layout_now(src_copy).unwrap_or(fallback_layout);
    if crate::barriers::holds(layout, crate::barriers::ACCESS_SHADER_RESOURCE) {
        return Some((false, None));
    }
    let [there, back] = crate::barriers::around(
        src,
        [sub, 0, 0, 0, 0, 0],
        layout,
        crate::barriers::ACCESS_SHADER_RESOURCE,
    );
    crate::barriers::record_textures(&list.list, &[there]);
    Some((false, Some([there, back])))
}

fn unbracket_src_from_srv(
    list: &HostList,
    src: &ID3D12Resource,
    legacy: bool,
    enhanced: Option<[crate::barriers::Texture; 2]>,
    legacy_after: D3D12_RESOURCE_STATES,
) {
    if legacy {
        // SAFETY: restore legacy state after dispatch.
        unsafe {
            list.list.ResourceBarrier(&[transition(
                src,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                legacy_after,
            )]);
        }
    } else if let Some([_, back]) = enhanced {
        crate::barriers::record_textures(&list.list, &[back]);
    }
}

fn convert_subresource_to_texture(
    host: &Host,
    list: &HostList,
    dst_res: This,
    dst: &ID3D12Resource,
    dst_sub: u32,
    dst_xyz: [u32; 3],
    src_res: This,
    src: &ID3D12Resource,
    src_copy: &std::sync::Arc<crate::resource::HostTexture>,
    src_sub: u32,
    src_coords: [u32; 3],
    extent: [u32; 3],
    fallback_layout: u32,
    legacy_src_state: D3D12_RESOURCE_STATES,
    msaa: bool,
) -> bool {
    let (dst_desc, src_desc) = unsafe { (dst.GetDesc(), src.GetDesc()) };
    if dst_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D
        || src_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D
    {
        return false;
    }
    let dst_title_fmt = crate::resource::title_format(dst_res);
    let dst_copy_fmt = srv_format(dst_desc.Format, dst_title_fmt);
    let src_title_fmt = crate::resource::title_format(src_res);
    let src_srv_fmt = srv_format(src_desc.Format, src_title_fmt);

    let mips = u32::from(src_desc.MipLevels).max(1);
    let mip = src_sub % mips;
    let slice = src_sub / mips;
    let src_bind = if msaa && src_desc.SampleDesc.Count > 1 {
        SourceBinding::Tex2DMS {
            res: src,
            fmt: src_srv_fmt,
            samples: src_desc.SampleDesc.Count,
        }
    } else if src_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        SourceBinding::Tex3D {
            res: src,
            fmt: src_srv_fmt,
            mip,
        }
    } else {
        SourceBinding::Tex2DArray {
            res: src,
            fmt: src_srv_fmt,
            mip,
            first_slice: slice,
        }
    };

    let Some((legacy, enhanced)) =
        bracket_src_for_srv(list, src_res, src, src_copy, src_sub, fallback_layout, legacy_src_state)
    else {
        return false;
    };

    let staged = dispatch_to_staging(host, list, &src_bind, src_coords, extent, dst_copy_fmt, 0, 0);
    unbracket_src_from_srv(list, src, legacy, enhanced, legacy_src_state);

    let Some((staging, dst_row_pitch)) = staged else {
        return false;
    };

    let from_loc = D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(&staging) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: dst_copy_fmt,
                    Width: extent[0],
                    Height: extent[1],
                    Depth: extent[2],
                    RowPitch: dst_row_pitch,
                },
            },
        },
    };
    let to_loc = D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(dst) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: dst_sub },
    };
    // SAFETY: `staging` is in `COPY_SOURCE` and kept on `list`; `dst` is in `COPY_DEST`.
    unsafe {
        list.list.CopyTextureRegion(
            &to_loc,
            dst_xyz[0],
            dst_xyz[1],
            dst_xyz[2],
            &from_loc,
            None,
        );
    }
    true
}

/// Converts every subresource of a mismatched `CopyResource(dst, src)` between
/// a stand-in target (`R8G8B8A8_UNORM` / `R16G16B16A16_FLOAT`) and a native
/// 16-bit / shared-exponent texture.
pub(crate) fn copy_resource_unlike(list_ptr: This, dst_res: This, src_res: This) -> bool {
    let (Some(host), Some((dst_copy, _)), Some((src_copy, _))) = (
        crate::host::host(),
        crate::resource::host_side(dst_res),
        crate::resource::host_side(src_res),
    ) else {
        return false;
    };
    let (dst, src) = (&dst_copy.texture, &src_copy.texture);
    let (dst_desc, src_desc) = unsafe { (dst.GetDesc(), src.GetDesc()) };
    let mips = u32::from(dst_desc.MipLevels).min(u32::from(src_desc.MipLevels)).max(1);
    let slices = if dst_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(dst_desc.DepthOrArraySize).min(u32::from(src_desc.DepthOrArraySize)).max(1)
    };

    let mut did_any = false;
    crate::list::with_state(list_ptr, |list, state| {
        crate::list::uses(list, dst_res, crate::list::COPY_DEST);
        crate::list::uses(list, src_res, crate::list::COPY_SOURCE);
        crate::texture::host_written(dst_res);
        for slice in 0..slices {
            for mip in 0..mips {
                let sub = slice * mips + mip;
                let w = mip_extent(dst_desc.Width, mip).min(mip_extent(src_desc.Width, mip));
                let h = mip_extent(u64::from(dst_desc.Height), mip).min(mip_extent(u64::from(src_desc.Height), mip));
                let d = if dst_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                    mip_extent(u64::from(dst_desc.DepthOrArraySize), mip)
                        .min(mip_extent(u64::from(src_desc.DepthOrArraySize), mip))
                } else {
                    1
                };
                if convert_subresource_to_texture(
                    host,
                    list,
                    dst_res,
                    dst,
                    sub,
                    [0, 0, 0],
                    src_res,
                    src,
                    &src_copy,
                    sub,
                    [0, 0, 0],
                    [w, h, d],
                    crate::barriers::LAYOUT_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    false,
                ) {
                    did_any = true;
                }
            }
        }
        if did_any {
            converted_banner(dst_res, src_res);
            state.after_foreign(list);
        }
    });
    did_any
}

/// Converts a mismatched `CopyTextureRegion` (texture-to-texture or
/// buffer-footprint-to-stand-in-texture).
#[allow(clippy::too_many_arguments)]
pub(crate) fn copy_region_unlike(
    list_ptr: This,
    dst_loc: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src_loc: CopyLocation,
    source_box: *const [u32; 6],
) -> bool {
    const FOOTPRINT: u32 = 1;
    let (Some(host), Some((dst_copy, _))) = (
        crate::host::host(),
        crate::resource::host_side(dst_loc.resource),
    ) else {
        return false;
    };
    let dst = &dst_copy.texture;
    let dst_desc = unsafe { dst.GetDesc() };
    let dst_sub = dst_loc.footprint.offset as u32;
    let dst_title_fmt = crate::resource::title_format(dst_loc.resource);
    let dst_copy_fmt = srv_format(dst_desc.Format, dst_title_fmt);

    if src_loc.kind == FOOTPRINT {
        let Some(bytes) = src_loc.footprint.bytes() else {
            return false;
        };
        let Some(data) = crate::list::buffer_range(src_loc.resource, src_loc.footprint.offset, bytes) else {
            return false;
        };
        let fp = src_loc.footprint.spec();
        let src_title_fmt = if matches!(crate::resource::pc_format(fp.0), 86 | 115 | 67) {
            crate::resource::pc_format(fp.0)
        } else {
            dst_title_fmt
        };
        let Some(src_bpp) = format_bytes_per_pixel(src_title_fmt) else {
            return false;
        };
        let box_vals = if source_box.is_null() {
            [0, 0, 0, fp.1, fp.2, fp.3]
        } else {
            // SAFETY: title pointer validated by caller contract.
            unsafe { *source_box }
        };
        let [bx, by, bz] = [box_vals[0], box_vals[1], box_vals[2]];
        let [w, h, d] = [
            box_vals[3].saturating_sub(bx),
            box_vals[4].saturating_sub(by),
            box_vals[5].saturating_sub(bz),
        ];
        if w == 0 || h == 0 || d != 1 {
            return false;
        }
        let byte_start =
            (u64::from(bz) * u64::from(fp.2) + u64::from(by)) * u64::from(fp.4) + u64::from(bx) * u64::from(src_bpp);
        let used_bytes = u64::from(h.saturating_sub(1)) * u64::from(fp.4) + u64::from(w) * u64::from(src_bpp);

        let mut ok = false;
        crate::list::with_state(list_ptr, |list, state| {
            let owned = crate::regions::owned(data as usize, bytes as usize);
            let (src_buf, base_offset, need_barrier) = if owned {
                let Some((shadow, at)) = crate::list::owned_footprint_source(list, host, data as u64, bytes) else {
                    return;
                };
                let Some(through) = host.uav_buffer(Pool::Bind, bytes) else {
                    return;
                };
                // Copy from card shadow into a dedicated buffer in `COMMON -> COPY_DEST -> NON_PIXEL_SHADER_RESOURCE`.
                unsafe {
                    list.list.CopyBufferRegion(&through, 0, &shadow, at, bytes);
                    list.list.ResourceBarrier(&[transition(
                        &through,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    )]);
                }
                list.keep(&through);
                (through, 0u64, false)
            } else {
                let Some((buffer, staging)) = list.upload(host, bytes) else {
                    return;
                };
                list.defer_fill(staging, data, bytes as usize, crate::host::StepFrom::FillFootprint);
                (buffer, 0u64, false)
            };
            let _ = need_barrier;
            let total_off = base_offset + byte_start;
            let word_offset = (total_off / 4) as u32;
            let byte_in_word = (total_off & 3) as u32;
            let num_words = (u64::from(byte_in_word) + used_bytes).div_ceil(4) as u32;

            crate::list::uses(list, dst_loc.resource, crate::list::COPY_DEST);
            crate::texture::host_written(dst_loc.resource);

            let src_bind = SourceBinding::Buffer {
                res: &src_buf,
                word_offset,
                num_words,
            };
            if let Some((staging, dst_row_pitch)) = dispatch_to_staging(
                host,
                list,
                &src_bind,
                [byte_in_word, fp.4, 0],
                [w, h, 1],
                dst_copy_fmt,
                src_title_fmt,
                src_bpp,
            ) {
                let from_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: unsafe { std::mem::transmute_copy(&staging) },
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: dst_copy_fmt,
                                Width: w,
                                Height: h,
                                Depth: 1,
                                RowPitch: dst_row_pitch,
                            },
                        },
                    },
                };
                let to_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: unsafe { std::mem::transmute_copy(dst) },
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: dst_sub },
                };
                unsafe {
                    list.list.CopyTextureRegion(&to_loc, x, y, z, &from_loc, None);
                }
                converted_banner(dst_loc.resource, src_loc.resource);
                state.after_foreign(list);
                ok = true;
            }
        });
        return ok;
    }

    let Some((src_copy, _)) = crate::resource::host_side(src_loc.resource) else {
        return false;
    };
    let src = &src_copy.texture;
    let src_desc = unsafe { src.GetDesc() };
    let src_sub = src_loc.footprint.offset as u32;
    let src_mip = src_sub % u32::from(src_desc.MipLevels).max(1);
    let sw = mip_extent(src_desc.Width, src_mip);
    let sh = mip_extent(u64::from(src_desc.Height), src_mip);
    let sd = if src_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mip_extent(u64::from(src_desc.DepthOrArraySize), src_mip)
    } else {
        1
    };
    let box_vals = if source_box.is_null() {
        [0, 0, 0, sw, sh, sd]
    } else {
        unsafe { *source_box }
    };
    let [sx, sy, sz] = [box_vals[0], box_vals[1], box_vals[2]];
    let extent = [
        box_vals[3].saturating_sub(sx),
        box_vals[4].saturating_sub(sy),
        box_vals[5].saturating_sub(sz),
    ];

    let mut ok = false;
    crate::list::with_state(list_ptr, |list, state| {
        crate::list::uses(list, dst_loc.resource, crate::list::COPY_DEST);
        crate::list::uses(list, src_loc.resource, crate::list::COPY_SOURCE);
        crate::texture::host_written(dst_loc.resource);
        ok = convert_subresource_to_texture(
            host,
            list,
            dst_loc.resource,
            dst,
            dst_sub,
            [x, y, z],
            src_loc.resource,
            src,
            &src_copy,
            src_sub,
            [sx, sy, sz],
            extent,
            crate::barriers::LAYOUT_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            false,
        );
        if ok {
            converted_banner(dst_loc.resource, src_loc.resource);
            state.after_foreign(list);
        }
    });
    ok
}

/// Converts a mismatched `ResolveSubresource[Region]` between a stand-in
/// target and a native 16-bit / shared-exponent texture.
pub(crate) fn resolve_unlike(
    list_ptr: This,
    dst_res: This,
    dst_sub: u32,
    src_res: This,
    src_sub: u32,
) -> bool {
    const RESOLVE_DEST: u32 = 0x1000;
    const RESOLVE_SOURCE: u32 = 0x2000;
    const LAYOUT_RESOLVE_SOURCE: u32 = 9;
    const LAYOUT_RESOLVE_DEST: u32 = 10;

    let (Some(host), Some((dst_copy, _)), Some((src_copy, _))) = (
        crate::host::host(),
        crate::resource::host_side(dst_res),
        crate::resource::host_side(src_res),
    ) else {
        return false;
    };
    let (dst, src) = (&dst_copy.texture, &src_copy.texture);
    let (dst_desc, src_desc) = unsafe { (dst.GetDesc(), src.GetDesc()) };
    let dst_mip = dst_sub % u32::from(dst_desc.MipLevels).max(1);
    let src_mip = src_sub % u32::from(src_desc.MipLevels).max(1);
    let w = mip_extent(dst_desc.Width, dst_mip).min(mip_extent(src_desc.Width, src_mip));
    let h = mip_extent(u64::from(dst_desc.Height), dst_mip).min(mip_extent(u64::from(src_desc.Height), src_mip));

    let mut ok = false;
    crate::list::with_state(list_ptr, |list, state| {
        crate::list::uses(list, dst_res, RESOLVE_DEST);
        crate::list::uses(list, src_res, RESOLVE_SOURCE);
        crate::texture::host_written(dst_res);

        let dst_bracket = if dst_copy.rest().is_some() {
            unsafe {
                list.list.ResourceBarrier(&[transition(
                    dst,
                    D3D12_RESOURCE_STATE_RESOLVE_DEST,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            None
        } else {
            let layout = list.layout_now(&dst_copy).unwrap_or(LAYOUT_RESOLVE_DEST);
            if crate::barriers::holds(layout, crate::barriers::ACCESS_COPY_DEST) {
                None
            } else {
                let [there, back] = crate::barriers::around(
                    dst,
                    [dst_sub, 0, 0, 0, 0, 0],
                    layout,
                    crate::barriers::ACCESS_COPY_DEST,
                );
                crate::barriers::record_textures(&list.list, &[there]);
                Some(back)
            }
        };

        ok = convert_subresource_to_texture(
            host,
            list,
            dst_res,
            dst,
            dst_sub,
            [0, 0, 0],
            src_res,
            src,
            &src_copy,
            src_sub,
            [0, 0, 0],
            [w, h, 1],
            LAYOUT_RESOLVE_SOURCE,
            D3D12_RESOURCE_STATE_RESOLVE_SOURCE,
            true,
        );

        if dst_copy.rest().is_some() {
            unsafe {
                list.list.ResourceBarrier(&[transition(
                    dst,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_RESOLVE_DEST,
                )]);
            }
        } else if let Some(back) = dst_bracket {
            crate::barriers::record_textures(&list.list, &[back]);
        }

        if ok {
            converted_banner(dst_res, src_res);
            state.after_foreign(list);
        }
    });
    ok
}

#[cfg(test)]
mod tests {
    use super::format_bytes_per_pixel;

    #[test]
    fn bytes_per_pixel_covers_stand_ins_and_native_targets() {
        assert_eq!(format_bytes_per_pixel(86), Some(2));
        assert_eq!(format_bytes_per_pixel(115), Some(2));
        assert_eq!(format_bytes_per_pixel(28), Some(4));
        assert_eq!(format_bytes_per_pixel(67), Some(4));
        assert_eq!(format_bytes_per_pixel(10), Some(8));
        assert_eq!(format_bytes_per_pixel(999), None);
    }
}
