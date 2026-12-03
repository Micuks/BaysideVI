// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted from ScarlettPort.

//! Mirrors without the title's rays: light for the mirror's view.
//!
//! The title draws what a mirror shows as a second view of its own: the
//! scene again from behind the glass (programs `*MirrorReflection*`), into
//! images the size of the picture, in a rectangle the size of the mirror on
//! screen. It lights that view with one full-screen draw for each kind of
//! material (`PS_MIRROR_PBR_MATERIAL_*`) into an image of its own, then draws
//! the sky and the air into the same image (`ps_mirror_volumetric_sky`), and
//! the rest of the frame shows the result where the mirror is.
//!
//! The lighting takes its indirect light from the probes the title's rays
//! fill. Without the rays the view has the sun's direct light alone, and a
//! room is black in it (first house, the bathroom: the lit image held a small
//! sunlit patch and nothing else).
//!
//! Here, right before the sky's draw, a pass of ours adds to the lit image
//! the light around times each texel's own colour. The light around is what
//! the stand-in for the indirect light gives the room itself
//! ([`crate::ambient::around`]): the mean of its points' light with a fifth
//! of the picture's slow mean, at the stand-in's own share, so that a wall
//! in the mirror is about as bright as the wall beside it. It has no
//! direction: the view is seen from behind the glass, where the picture's
//! points are not. The colour is the view's own (the image the view's
//! material mask is made from, `ps_generate_material_mask`, which is where
//! its address is taken). Where the view drew nothing its colour is black
//! and nothing is added: the sky's draw fills those texels.
//!
//! `VICTORY_MIRROR_AMBIENT=<multiple>` of that light (default 1; `0`: off).
//! Nothing is added while the stand-in for the indirect light is off or has
//! kept no frame yet, nor while the title's rays run.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::s;

use crate::descriptor::DynamicRange;
use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::object::This;
use crate::resource::HostTexture;

/// A pixel program's part in a mirror's view.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Part {
    /// Makes the view's material mask from its colour and depth.
    Mask,
    /// Draws the sky into the view's lit image: the first draw after the
    /// materials' lighting.
    Sky,
}

/// The pixel program's part, by its name in the container.
pub(crate) fn part(container: &[u8]) -> Option<Part> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if has(b"ps_mirror_volumetric_sky") {
        Some(Part::Sky)
    } else if has(b"ps_generate_material_mask") {
        Some(Part::Mask)
    } else {
        None
    }
}

/// The multiple of the light around a mirror's view is given; 0: none.
pub(crate) fn level() -> f32 {
    if crate::pipeline::builder_allowed() {
        return 0.0;
    }
    crate::live::MIRROR_AMBIENT.get()
}

pub(crate) fn level_at_start() -> f32 {
    parse(std::env::var("VICTORY_MIRROR_AMBIENT").ok().as_deref())
}

fn parse(set: Option<&str>) -> f32 {
    match set.map(str::trim) {
        None | Some("") => 1.0,
        Some(v) => v
            .parse::<f32>()
            .ok()
            .filter(|l| l.is_finite() && *l >= 0.0)
            .unwrap_or(1.0)
            .min(16.0),
    }
}

/// A bound mirror pipeline, if the run uses the ambient stand-in. Keep
/// timestamps even when the live slider is temporarily at zero.
pub(crate) fn pipeline_part(pipeline: This) -> Option<Part> {
    if pipeline.is_null()
        || crate::pipeline::builder_allowed()
        || crate::ambient::level_at_start() == 0.0
    {
        return None;
    }
    crate::pipeline::mirror_part(pipeline)
}

#[derive(Clone)]
pub(crate) struct Colour {
    texture: Arc<HostTexture>,
    view: ColourView,
}

#[derive(Clone, Copy)]
struct ColourView {
    format: DXGI_FORMAT,
    mip: u32,
    size: [u32; 2],
}

impl Colour {
    pub(crate) fn new(
        texture: Arc<HostTexture>,
        resource: &D3D12_RESOURCE_DESC,
        desc: Option<&[u32; 10]>,
    ) -> Option<Self> {
        // Views of partial or streamed copies can have their mips rebased
        // by the title's descriptor translation.
        if texture.base != 0 || texture.tiled.is_some() || texture.prefilled.load(Relaxed) != 0 {
            return None;
        }
        Some(Self {
            texture,
            view: colour_view(resource, desc)?,
        })
    }
}

/// The frame's mask, including a recognized source with an unsupported view.
pub(crate) type Mask = (Option<Colour>, u64);

type WeakColour = (Weak<HostTexture>, ColourView);

/// A late translation must not replace a newer frame's mask. The shared
/// entry does not keep a texture alive after its recording releases it.
static COLOUR: Mutex<Option<(Option<WeakColour>, u64)>> = Mutex::new(None);

pub(crate) fn note_colour(own: &mut Option<Mask>, colour: Option<Colour>, frame: u64) {
    let shared = colour
        .as_ref()
        .map(|c| (Arc::downgrade(&c.texture), c.view));
    note_latest(
        &mut COLOUR.lock().unwrap_or_else(|e| e.into_inner()),
        shared,
        frame,
    );
    *own = Some((colour, frame));
}

fn note_latest<T>(last: &mut Option<(T, u64)>, colour: T, frame: u64) {
    if last.as_ref().is_none_or(|(_, noted)| frame >= *noted) {
        *last = Some((colour, frame));
    }
}

/// Take the mask of this frame or one apart, from this recording first.
pub(crate) fn colour(frame: u64, own: Option<&Mask>) -> Option<(Colour, u64)> {
    if let Some((colour, noted)) = own.and_then(|mask| in_frame(frame, mask, mask.1)) {
        return Some((colour.clone()?, *noted));
    }
    let (colour, noted) = COLOUR.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    let (texture, view) = in_frame(frame, colour?, noted)?;
    Some((
        Colour {
            texture: texture.upgrade()?,
            view,
        },
        noted,
    ))
}

fn in_frame<T>(frame: u64, colour: T, noted: u64) -> Option<T> {
    (noted.abs_diff(frame) <= 1).then_some(colour)
}

/// Passes recorded since the start (the first three are logged).
static LIT: AtomicU64 = AtomicU64::new(0);

/// Since the last line of the log, of the skies of a mirror's view drawn
/// with the light on: those given the pass, those with no colour noted near
/// their frame, those the pass refused (`light` false: sizes, format, the
/// stand-in not ready, no rectangle); and of them those given the colour of
/// a mask a frame apart. Each sky is counted once, at its end, in one of the
/// first three, so a line never shows half of one.
static SKIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A sky of title frame `frame` drawn with the light on: the colour found
/// for it ([`colour`]), and whether the pass was recorded.
pub(crate) fn counted(frame: u64, found: Option<u64>, lit: bool) {
    let kind = match (found, lit) {
        (None, _) => 1,
        (Some(_), true) => 0,
        (Some(_), false) => 2,
    };
    SKIES[kind].fetch_add(1, Relaxed);
    if found.is_some_and(|noted| noted != frame) {
        SKIES[3].fetch_add(1, Relaxed);
    }
}

/// For the frame-rate line, while mirrors' views are drawn.
pub(crate) fn line() {
    let [lit, none, refused, apart] = [0, 1, 2, 3].map(|i| SKIES[i].swap(0, Relaxed));
    let skies = lit + none + refused;
    if skies > 0 {
        tracing::info!(
            "mirrors' views since the last line (VICTORY_MIRROR_AMBIENT={}): {skies} skies drawn: {lit} given the light around before them, {none} without a colour noted near their frame, {refused} refused by the pass; {apart} with the colour of a mask a frame apart",
            level()
        );
    }
}

/// The stand-in's buffers as `crate::ambient` lays them out: 64 x 36 cells
/// and then their slow mean; 160 x 90 points of three entries, each colour's
/// light in `w`.
const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0)), UAV(u1), UAV(u2)"
#define CELLS (64 * 36)
#define PX 160
cbuffer Set : register(b0) { float level; float decode; float constant; float spare; };
Texture2D<float4> colour : register(t0);
RWStructuredBuffer<float4> cells : register(u1);
RWStructuredBuffer<float4> points : register(u2);
struct Corner {
    float4 at : SV_Position;
    nointerpolation float3 around : AROUND;
};
// The light around, once for the triangle: the constant, or the mean of one
// point in a hundred with a fifth of the picture's slow mean (as the
// resolve's stand-in mixes them for a texel).
[RootSignature(RS)]
Corner corner(uint i : SV_VertexID) {
    Corner c;
    c.at = float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
    if (constant > 0.0) {
        c.around = float3(1.0, 0.98, 0.94) * constant;
        return c;
    }
    float3 sum = 0.0;
    for (uint y = 0; y < 9; y++) for (uint x = 0; x < 16; x++) {
        uint at0 = ((y * 10 + 5) * PX + x * 10 + 5) * 3;
        float3 l = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
        sum += any(isnan(l)) || any(isinf(l)) ? 0.0 : max(l, 0.0);
    }
    float3 mean = cells[CELLS].rgb;
    mean = any(isnan(mean)) || any(isinf(mean)) ? 0.0 : max(mean, 0.0);
    c.around = lerp(sum / 144.0, mean, 0.2) * level;
    return c;
}
[RootSignature(RS)]
float4 light(Corner at) : SV_Target {
    float3 c = max(colour.Load(int3(int2(at.at.xy), 0)).rgb, 0.0);
    if (decode > 0.0) c = pow(c, 2.2);
    return float4(c * at.around, 0.0);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    vs: Vec<u8>,
    ps: Vec<u8>,
    /// One pipeline for each format of a lit image met.
    made: Mutex<Vec<(i32, Option<ID3D12PipelineState>)>>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn pass() -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let made = || -> windows::core::Result<Pass> {
            let vs = crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1"))?;
            let ps = crate::host::compile(SOURCE, s!("light"), s!("ps_5_1"))?;
            // SAFETY: the root signature is inside the pixel shader.
            let root = unsafe { host.device.CreateRootSignature(0, &ps[..])? };
            Ok(Pass {
                root,
                vs,
                ps,
                made: Mutex::default(),
            })
        };
        made()
            .inspect_err(|e| tracing::warn!(error = %e, "no light for mirrors' views"))
            .ok()
    })
    .as_ref()
}

impl Pass {
    /// The pipeline that adds into a target of `format`.
    fn pipeline(&self, device: &ID3D12Device, format: DXGI_FORMAT) -> Option<ID3D12PipelineState> {
        if let Some((_, pipeline)) = self
            .made
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|m| m.0 == format.0)
        {
            return pipeline.clone();
        }
        let pipeline = self
            .make(device, format)
            .inspect_err(|e| tracing::warn!(error = %e, format = format.0, "no pipeline to light a mirror's view of this format"))
            .ok();
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cached)) = made.iter().find(|m| m.0 == format.0) {
            return cached.clone();
        }
        made.push((format.0, pipeline.clone()));
        pipeline
    }

    fn make(
        &self,
        device: &ID3D12Device,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        let mut blend = D3D12_BLEND_DESC::default();
        // What is there, plus ours.
        blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ONE,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ZERO,
            DestBlendAlpha: D3D12_BLEND_ONE,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            RenderTargetWriteMask: 0xf,
            ..Default::default()
        };
        let mut formats = [DXGI_FORMAT(0); 8];
        formats[0] = format;
        // SAFETY: the description points at live data and never releases its pointer.
        unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                VS: code(&self.vs[..]),
                PS: code(&self.ps[..]),
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc)
        }
    }
}

fn mip_size(resource: &D3D12_RESOURCE_DESC, mip: u32) -> Option<[u32; 2]> {
    if resource.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || resource.DepthOrArraySize != 1
        || resource.SampleDesc.Count != 1
        || resource.SampleDesc.Quality != 0
        || mip >= u32::from(resource.MipLevels)
    {
        return None;
    }
    let width = u32::try_from(resource.Width).ok()?;
    Some([
        width.checked_shr(mip)?.max(1),
        resource.Height.checked_shr(mip)?.max(1),
    ])
}

fn colour_view(resource: &D3D12_RESOURCE_DESC, desc: Option<&[u32; 10]>) -> Option<ColourView> {
    if resource.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 != 0 {
        return None;
    }
    // A Texture2D SRV starts its union at word 4. The pass uses Load at
    // view-relative mip zero and supports the default component mapping.
    let (format, mip) = match desc {
        None => (resource.Format, 0),
        Some([format, dimension, mapping, _, mip, levels, 0, min_lod, ..])
            if *dimension == D3D12_SRV_DIMENSION_TEXTURE2D.0 as u32
                && *mapping == D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING
                && *levels != 0
                && f32::from_bits(*min_lod) == 0.0 =>
        {
            let available = u32::from(resource.MipLevels).checked_sub(*mip)?;
            if *levels != u32::MAX && *levels > available {
                return None;
            }
            (
                DXGI_FORMAT(crate::resource::pc_format(*format) as i32),
                *mip,
            )
        }
        _ => return None,
    };
    if !matches!(
        format,
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
    ) || (resource.Format != DXGI_FORMAT_R8G8B8A8_TYPELESS && resource.Format != format)
    {
        return None;
    }
    Some(ColourView {
        format,
        mip,
        size: mip_size(resource, mip)?,
    })
}

fn target_view(
    resource: &D3D12_RESOURCE_DESC,
    desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
) -> Option<(DXGI_FORMAT, [u32; 2])> {
    let (format, mip) = match desc {
        None => (resource.Format, 0),
        Some(desc) if desc.ViewDimension == D3D12_RTV_DIMENSION_TEXTURE2D => {
            // SAFETY: the dimension selects the Texture2D union member.
            let view = unsafe { desc.Anonymous.Texture2D };
            if view.PlaneSlice != 0 {
                return None;
            }
            let format = if desc.Format == DXGI_FORMAT_UNKNOWN {
                resource.Format
            } else {
                desc.Format
            };
            (format, view.MipSlice)
        }
        _ => return None,
    };
    Some((format, mip_size(resource, mip)?))
}

fn clip_rect(viewport: &D3D12_VIEWPORT, scissor: &RECT, [width, height]: [u32; 2]) -> Option<RECT> {
    let [x, y, w, h] = [
        viewport.TopLeftX,
        viewport.TopLeftY,
        viewport.Width,
        viewport.Height,
    ]
    .map(f64::from);
    if ![x, y, w, h].iter().all(|v| v.is_finite())
        || w <= 0.0
        || h <= 0.0
        || !(0.0..=viewport.MaxDepth).contains(&viewport.MinDepth)
        || !(0.0..=1.0).contains(&viewport.MaxDepth)
    {
        return None;
    }
    // The viewport covers pixels whose centres lie between its edges.
    let pixel = |edge: f64| (edge - 0.5).ceil() as i32;
    let rect = RECT {
        left: scissor.left.max(pixel(x)).max(0),
        top: scissor.top.max(pixel(y)).max(0),
        right: scissor
            .right
            .min(pixel(x + w))
            .min(i32::try_from(width).ok()?),
        bottom: scissor
            .bottom
            .min(pixel(y + h))
            .min(i32::try_from(height).ok()?),
    };
    (rect.left < rect.right && rect.top < rect.bottom).then_some(rect)
}

/// Owns the GPU descriptor and what it names for the host recording's
/// lifetime. The heap can outlive the title's descriptor-heap object.
pub(crate) struct Slot {
    heap: Arc<HostHeap>,
    range: DynamicRange,
    _source: ID3D12Resource,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.range.null_and_release(&self.heap);
    }
}

/// Lights the texture view in output slot zero. The caller restores draw state.
pub(crate) fn light(
    list: &HostList,
    target: &Arc<HostTexture>,
    target_desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    colour: &Colour,
    viewport: &D3D12_VIEWPORT,
    scissor: &RECT,
    heap: usize,
) -> Option<()> {
    let source = &colour.texture;
    let multiple = level();
    if multiple == 0.0 || Arc::ptr_eq(target, source) || target.base != 0 || target.tiled.is_some()
    {
        return None;
    }
    // SAFETY: the caller holds the target copy.
    let to = unsafe { target.texture.GetDesc() };
    let (format, size) = target_view(&to, target_desc)?;
    if size != colour.view.size {
        return None;
    }
    let rect = clip_rect(viewport, scissor, size)?;
    let (cells, points, share, constant) = crate::ambient::around()?;
    let (level, constant) = (share * multiple, constant * multiple);
    let host = host()?;
    let pass = pass()?;
    let pipeline = pass.pipeline(&host.device, format)?;
    // Pin under the registry lock so the host heap and its allocator can
    // safely outlive the title heap.
    let views =
        crate::descriptor::with_heap(heap, crate::descriptor::Heap::shared_host).flatten()?;
    let slot = views.dynamic(1)?;
    let binding = Slot {
        range: DynamicRange::new(heap, &views, slot, 1),
        heap: views,
        _source: source.texture.clone(),
    };
    let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: colour.view.format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MostDetailedMip: colour.view.mip,
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    binding
        .heap
        .mirror_srv(&host.device, slot, &source.texture, &srv);
    let gpu = binding.heap.gpu_handle(slot);
    // The source's stored colour uses the sRGB curve. When the title's
    // selected view is UNORM the shader decodes it itself.
    let decode = if colour.view.format == DXGI_FORMAT_R8G8B8A8_UNORM {
        1.0f32
    } else {
        0.0
    };
    let words = [level.to_bits(), decode.to_bits(), constant.to_bits(), 0];
    list.settle(target, D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32);
    list.settle(source, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 as u32);
    list.keep(cells);
    list.keep(points);
    list.keep(&pipeline);
    let l = &list.list;
    if constant == 0.0 {
        crate::ambient::uav_barriers(l, &[cells, points]);
    }
    // SAFETY: an open list and a live heap slot. The recording owns the
    // slot, source and target until its GPU work is done.
    unsafe {
        let state = l.quiet();
        state.SetDescriptorHeaps(&[Some(binding.heap.heap.clone())]);
        state.SetGraphicsRootSignature(&pass.root);
        state.SetPipelineState(&pipeline);
        state.SetGraphicsRoot32BitConstants(0, 4, words.as_ptr().cast(), 0);
        state.SetGraphicsRootDescriptorTable(1, gpu);
        state.SetGraphicsRootUnorderedAccessView(2, cells.GetGPUVirtualAddress());
        state.SetGraphicsRootUnorderedAccessView(3, points.GetGPUVirtualAddress());
        {
            let views = host.target_views();
            let rtv = views.rtv(0, Some(&target.texture), target_desc);
            state.OMSetRenderTargets(1, Some(&rtv), false, None);
        }
        state.RSSetViewports(std::slice::from_ref(viewport));
        state.RSSetScissorRects(&[rect]);
        state.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(
            4,
        ));
        l.DrawInstanced(3, 1, 0, 0);
    }
    list.keep_mirror_slot(binding);
    list.changed_something();
    let n = LIT.fetch_add(1, Relaxed);
    if n < 3 {
        tracing::info!(
            level,
            constant,
            ?size,
            rect = ?[rect.left, rect.top, rect.right, rect.bottom],
            format = format.0,
            "a mirror's view is given the light around (VICTORY_MIRROR_AMBIENT)"
        );
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_by_name() {
        assert_eq!(
            part(b"..ps_mirror_volumetric_sky_c35156a8_Wrapped.."),
            Some(Part::Sky)
        );
        assert_eq!(
            part(b"..ps_generate_material_mask_e3b05401_Wrapped.."),
            Some(Part::Mask)
        );
        // the other mirror programs are none of ours
        assert_eq!(
            part(b"..ps_mirror_volumetric_scattering_transmittance_c35156a8.."),
            None
        );
        assert_eq!(part(b"..ps_mirror_taa_default.."), None);
        assert_eq!(part(b"..PS_MIRROR_PBR_MATERIAL_STANDARD.."), None);
    }

    /// Both programs of the pass compile (the root signature is in each).
    #[test]
    fn the_pass_builds() {
        crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1")).unwrap();
        crate::host::compile(SOURCE, s!("light"), s!("ps_5_1")).unwrap();
    }

    #[test]
    fn repeated_submissions_keep_the_mirror_slot_until_reset() {
        let Some(host) = host() else { return };
        let heap = Arc::new(HostHeap::new(false, 4).unwrap());
        let heap_life = Arc::downgrade(&heap);
        let list = host.new_list().unwrap();
        let mut source: Option<ID3D12Resource> = None;
        // SAFETY: a plain, one-pixel texture created on the list's device.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: 1,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    None,
                    &mut source,
                )
                .unwrap();
        }
        let source = source.unwrap();
        let slot = heap.dynamic(1).unwrap();
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        };
        heap.mirror_srv(&host.device, slot, &source, &srv);
        // SAFETY: this list is open and the heap contains the table's SRV.
        unsafe {
            let recording = list.list.quiet();
            recording.SetDescriptorHeaps(&[Some(heap.heap.clone())]);
            recording.SetGraphicsRootSignature(&pass().unwrap().root);
            recording.SetGraphicsRootDescriptorTable(1, heap.gpu_handle(slot));
        }
        list.keep_mirror_slot(Slot {
            range: DynamicRange::new(0, &heap, slot, 1),
            heap,
            _source: source,
        });
        list.close();
        let mut state = crate::draw::State::default();
        for _ in 0..2 {
            host.execute(&[&list]);
            state.tables_done();
            assert!(heap_life.upgrade().is_some());
        }
        list.reset();
        let (send, done) = std::sync::mpsc::channel();
        crate::host::later(move || send.send(()).unwrap());
        done.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(heap_life.upgrade().is_none());
    }

    #[test]
    fn a_sky_accepts_a_recent_mask_and_a_late_mask_cannot_replace_it() {
        let mut last = None;
        note_latest(&mut last, 0xa000, 10);
        note_latest(&mut last, 0xc000, 9);
        assert_eq!(last, Some((0xa000, 10)));
        assert_eq!(in_frame(9, 0xa000, 10), Some(0xa000));
        assert_eq!(in_frame(10, 0xa000, 10), Some(0xa000));
        assert_eq!(in_frame(11, 0xa000, 10), Some(0xa000));
        assert_eq!(in_frame(12, 0xa000, 10), None);
    }

    #[test]
    fn an_unusable_mask_replaces_both_recording_and_shared_state() {
        let mut own = Some((None, 9));
        *COLOUR.lock().unwrap() = Some((Some((Weak::new(), ColourView {
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            mip: 0,
            size: [128, 64],
        })), 9));
        note_colour(&mut own, None, 10);
        assert!(matches!(own, Some((None, 10))));
        assert!(matches!(*COLOUR.lock().unwrap(), Some((None, 10))));
        assert!(colour(10, own.as_ref()).is_none());
        assert!(colour(11, None).is_none());
        *COLOUR.lock().unwrap() = None;
    }

    #[test]
    fn view_formats_and_selected_mips_are_preserved() {
        let texture = |width, height| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width,
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 4,
            Format: DXGI_FORMAT_R8G8B8A8_TYPELESS,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let source = texture(512, 256);
        let mut srv = [
            DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32,
            D3D12_SRV_DIMENSION_TEXTURE2D.0 as u32,
            D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            0,
            2,
            1,
            0,
            0,
            0,
            0,
        ];
        let colour = colour_view(&source, Some(&srv)).unwrap();
        assert_eq!(colour.format, DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!(colour.mip, 2);
        assert_eq!(colour.size, [128, 64]);

        let target = texture(256, 128);
        let mut rtv = D3D12_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
            ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_RTV {
                    MipSlice: 1,
                    PlaneSlice: 0,
                },
            },
        };
        assert_eq!(
            target_view(&target, Some(&rtv)),
            Some((rtv.Format, colour.size))
        );
        rtv.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
        assert!(target_view(&target, Some(&rtv)).is_none());

        srv[6] = 1;
        assert!(colour_view(&source, Some(&srv)).is_none());
        srv[6] = 0;
        srv[4] = 4;
        assert!(colour_view(&source, Some(&srv)).is_none());
        srv[4] = 2;
        srv[2] = 0;
        assert!(colour_view(&source, Some(&srv)).is_none());
    }

    #[test]
    fn the_light_stays_inside_the_viewport_scissor_and_mip() {
        let mut viewport = D3D12_VIEWPORT {
            TopLeftX: 8.0,
            TopLeftY: 15.0,
            Width: 24.0,
            Height: 18.0,
            MaxDepth: 1.0,
            ..Default::default()
        };
        let full = RECT {
            left: 0,
            top: 0,
            right: 64,
            bottom: 64,
        };
        assert_eq!(
            clip_rect(&viewport, &full, [64, 64]),
            Some(RECT {
                left: 8,
                top: 15,
                right: 32,
                bottom: 33
            })
        );
        let inset = RECT {
            left: 12,
            top: 20,
            right: 50,
            bottom: 27,
        };
        assert_eq!(
            clip_rect(&viewport, &inset, [16, 24]),
            Some(RECT {
                left: 12,
                top: 20,
                right: 16,
                bottom: 24
            })
        );
        assert_eq!(clip_rect(&viewport, &inset, [8, 10]), None);
        viewport.TopLeftX = 8.75;
        assert_eq!(clip_rect(&viewport, &full, [64, 64]).unwrap().left, 9);
        viewport.Height = f32::NAN;
        assert_eq!(clip_rect(&viewport, &full, [64, 64]), None);
    }

    #[test]
    fn levels() {
        assert_eq!(parse(None), 1.0);
        assert_eq!(parse(Some("")), 1.0);
        assert_eq!(parse(Some("0")), 0.0);
        assert_eq!(parse(Some(" 2.5 ")), 2.5);
        assert_eq!(parse(Some("-1")), 1.0);
        assert_eq!(parse(Some("x")), 1.0);
        assert_eq!(parse(Some("100")), 16.0);
    }
}
