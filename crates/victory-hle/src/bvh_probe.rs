//! What the title asks of its ray-tracing structure builder
//! (`XboxBvhBuilder.dll`), counted per frame (`VICTORY_BVH_PROBE`).
//!
//! The title does not call a ray-tracing API of the runtime: it links the
//! console SDK's builder, a DLL of its package that records compute
//! dispatches into the title's lists (`docs/fork-ray-tracing.md`). Its three
//! entry points take the standard D3D12 descriptions, though: a batch of
//! builds (destination, inputs with their flags and geometry, source and
//! scratch memory), copies by mode (clone, compact, ...) and batches of
//! rehydrations of the structures the title ships packed. The probe binds
//! the title's imports of them to wrappers that count what each call asks
//! and call the DLL as before: nothing it asks is changed.
//!
//! What it tells: how many bottom and top levels are built afresh and how
//! many refitted (`PERFORM_UPDATE`) each frame, with how many geometries,
//! triangles and instances, and the build flags; the copies by mode; the
//! rehydrations. That is how often the title rebuilds and refits, and the
//! first thing a host-side (DXR) build would need: the geometry
//! descriptions of the dynamic structures.
//!
//! On while the builder runs (`VICTORY_BVH_BUILDER=1`) unless
//! `VICTORY_BVH_PROBE=0`; `VICTORY_BVH_PROBE=1` turns it on without the
//! builder.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

pub(crate) const BUILDER_DLL: &str = "XboxBvhBuilder.dll";

/// The builder's exports the probe wraps, in [`ORIGINAL`]'s order.
const NAMES: [&str; 3] = [
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
    "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
];

/// The DLL's own addresses of [`NAMES`].
static ORIGINAL: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// Whether the probe is on (`VICTORY_BVH_PROBE`, see the module).
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_BVH_PROBE").as_deref().map(str::trim) {
        Ok("0") => false,
        Ok("1") => true,
        _ => std::env::var("VICTORY_BVH_BUILDER").is_ok_and(|v| v.trim() == "1"),
    })
}

// The D3D12 descriptions, as d3d12.h lays them out (the console's header
// has the same ones).

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Inputs {
    kind: u32,
    flags: u32,
    count: u32,
    layout: u32,
    /// Instance descriptions' GPU address (top level), or a pointer to the
    /// geometry descriptions (layout 0) or to pointers to them (layout 1).
    descs: u64,
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`.
#[repr(C)]
#[derive(Clone, Copy)]
struct BuildDesc {
    dest: u64,
    inputs: Inputs,
    source: u64,
    scratch: u64,
}

/// `D3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2`.
#[repr(C)]
#[derive(Clone, Copy)]
struct BatchedDesc2 {
    desc: BuildDesc,
    postbuild_count: u32,
    postbuild: u64,
    extra_size: usize,
    extra: u64,
}

/// `D3D12_RAYTRACING_GEOMETRY_DESC`.
#[repr(C)]
struct GeometryDesc {
    kind: u32,
    flags: u32,
    data: GeometryData,
}

#[repr(C)]
union GeometryData {
    triangles: TrianglesDesc,
    aabbs: AabbsDesc,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TrianglesDesc {
    transform: u64,
    index_format: u32,
    vertex_format: u32,
    index_count: u32,
    vertex_count: u32,
    index_buffer: u64,
    vertex_start: u64,
    vertex_stride: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AabbsDesc {
    count: u64,
    start: u64,
    stride: u64,
}

enum Geometry {
    Triangles(TrianglesDesc),
    Aabbs(AabbsDesc),
}

const _: () = assert!(size_of::<Inputs>() == 24);
const _: () = assert!(size_of::<BuildDesc>() == 48);
const _: () = assert!(size_of::<BatchedDesc2>() == 80);
const _: () = assert!(size_of::<GeometryDesc>() == 56);

const TOP: u32 = 0;
const ALLOW_UPDATE: u32 = 0x1;
const ALLOW_COMPACTION: u32 = 0x2;
const FAST_TRACE: u32 = 0x4;
const FAST_BUILD: u32 = 0x8;
const MINIMIZE_MEMORY: u32 = 0x10;
const PERFORM_UPDATE: u32 = 0x20;
const TRIANGLES: u32 = 0;
const AABBS: u32 = 1;
/// `DXGI_FORMAT_UNKNOWN`: a geometry without indices.
const NO_INDICES: u32 = 0;

/// What the calls asked since the last line.
#[derive(Default, Debug, Clone, PartialEq)]
struct Counts {
    calls: u64,
    /// Bottom levels built afresh, refitted; top levels the same.
    bottom: u64,
    bottom_refits: u64,
    top: u64,
    top_refits: u64,
    /// Refits from another structure (source not the destination).
    refits_elsewhere: u64,
    geometries: u64,
    triangles: u64,
    aabbs: u64,
    instances: u64,
    /// Bottom-level triangles of refits.
    refit_triangles: u64,
    /// Builds with each flag.
    allow_update: u64,
    compaction: u64,
    fast_trace: u64,
    fast_build: u64,
    minimize: u64,
    postbuild: u64,
    /// The largest bottom level's triangles.
    largest: u64,
    /// Copies by mode (clone, compact, the rest).
    copies: [u64; 3],
    rehydrate_calls: u64,
    rehydrated: u64,
}

impl Counts {
    /// Adds one build.
    fn build(&mut self, desc: &BuildDesc, geometries: &[Geometry], postbuild: u32) {
        let i = &desc.inputs;
        let refit = i.flags & PERFORM_UPDATE != 0;
        if i.kind == TOP {
            if refit {
                self.top_refits += 1;
            } else {
                self.top += 1;
            }
            self.instances += u64::from(i.count);
        } else {
            if refit {
                self.bottom_refits += 1;
            } else {
                self.bottom += 1;
            }
            self.geometries += u64::from(i.count);
            let mut triangles = 0;
            for g in geometries {
                match g {
                    Geometry::Triangles(g) => {
                        let n = if g.index_format == NO_INDICES { g.vertex_count } else { g.index_count };
                        triangles += u64::from(n / 3);
                    }
                    Geometry::Aabbs(g) => self.aabbs += g.count,
                }
            }
            self.triangles += triangles;
            if refit {
                self.refit_triangles += triangles;
            }
            self.largest = self.largest.max(triangles);
        }
        if refit && desc.source != 0 && desc.source != desc.dest {
            self.refits_elsewhere += 1;
        }
        let flag = |f: u32| u64::from(i.flags & f != 0);
        self.allow_update += flag(ALLOW_UPDATE);
        self.compaction += flag(ALLOW_COMPACTION);
        self.fast_trace += flag(FAST_TRACE);
        self.fast_build += flag(FAST_BUILD);
        self.minimize += flag(MINIMIZE_MEMORY);
        self.postbuild += u64::from(postbuild);
    }
}

struct State {
    counts: Counts,
    /// When the last line was written, and the frame then.
    since: std::time::Instant,
    frame: u64,
    /// Vertex and index formats seen (each said once).
    formats: Vec<(u32, u32)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Every so many seconds a line.
const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs `f` on the counts, and writes the line when it is time.
fn tally(f: impl FnOnce(&mut Counts, &mut Vec<(u32, u32)>)) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let s = state.get_or_insert_with(|| State {
        counts: Counts::default(),
        since: std::time::Instant::now(),
        frame: crate::frames_begun(),
        formats: Vec::new(),
    });
    f(&mut s.counts, &mut s.formats);
    if s.since.elapsed() < EVERY {
        return;
    }
    let frame = crate::frames_begun();
    let frames = frame.saturating_sub(s.frame).max(1) as f64;
    let c = std::mem::take(&mut s.counts);
    s.since = std::time::Instant::now();
    s.frame = frame;
    drop(state);
    tracing::info!("{}", line(&c, frames));
}

/// The line for `c` over `frames` frames.
fn line(c: &Counts, frames: f64) -> String {
    let per = |n: u64| n as f64 / frames;
    let builds = (c.bottom + c.bottom_refits + c.top + c.top_refits).max(1) as f64;
    let share = |n: u64| 100.0 * n as f64 / builds;
    format!(
        "structure builder calls per frame (VICTORY_BVH_PROBE): {:.1} batches; bottom levels {:.1} built and {:.1} refitted, \
         top levels {:.1} built and {:.1} refitted ({:.1} refits from another structure); {:.1} geometries, {:.0} triangles \
         ({:.0} of them refitted, the largest level {} since the last line), {:.1} boxes, {:.0} instances; flags of the builds: \
         allow update {:.0}%, compaction {:.0}%, fast trace {:.0}%, fast build {:.0}%, least memory {:.0}%; {:.1} sizes asked; \
         copies {:.1} clones, {:.1} compactions, {:.1} other; {:.2} rehydration batches of {:.1} structures",
        per(c.calls),
        per(c.bottom),
        per(c.bottom_refits),
        per(c.top),
        per(c.top_refits),
        per(c.refits_elsewhere),
        per(c.geometries),
        per(c.triangles),
        per(c.refit_triangles),
        c.largest,
        per(c.aabbs),
        per(c.instances),
        share(c.allow_update),
        share(c.compaction),
        share(c.fast_trace),
        share(c.fast_build),
        share(c.minimize),
        per(c.postbuild),
        per(c.copies[0]),
        per(c.copies[1]),
        per(c.copies[2]),
        per(c.rehydrate_calls),
        per(c.rehydrated),
    )
}

/// The geometry descriptions of a bottom-level build's inputs.
///
/// # Safety
///
/// `i` is a description the title passes, whose pointers are valid for the
/// call.
unsafe fn geometries(i: &Inputs) -> Vec<Geometry> {
    if i.kind == TOP || i.descs == 0 || i.count > 1 << 20 {
        return Vec::new();
    }
    let n = i.count as usize;
    // SAFETY: per the contract, `count` descriptions or pointers to them.
    unsafe {
        match i.layout {
            0 => (0..n)
                .filter_map(|k| geometry((i.descs as *const GeometryDesc).add(k)))
                .collect(),
            1 => std::slice::from_raw_parts(i.descs as *const *const GeometryDesc, n)
                .iter()
                .filter_map(|&p| geometry(p))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Read only the member the title initialized, after checking the tag.
/// `desc` must be null or point to a live native geometry description.
unsafe fn geometry(desc: *const GeometryDesc) -> Option<Geometry> {
    if desc.is_null() {
        return None;
    }
    // SAFETY: the tag is initialized and determines which member is valid.
    unsafe {
        match (&raw const (*desc).kind).read() {
            TRIANGLES => Some(Geometry::Triangles((&raw const (*desc).data.triangles).read())),
            AABBS => Some(Geometry::Aabbs((&raw const (*desc).data.aabbs).read())),
            _ => None,
        }
    }
}

type BuildFn = extern "system" fn(usize, usize, u32, *const BatchedDesc2);
type CopyFn = extern "system" fn(usize, usize, u64, u64, u32);
type RehydrateFn = extern "system" fn(usize, usize, u32, *const BuildDesc, *const u64) -> i32;

extern "system" fn build(this: usize, list: usize, count: u32, descs: *const BatchedDesc2) {
    if !descs.is_null() && count < 1 << 20 {
        // SAFETY: the title passes `count` descriptions, valid for the call.
        let all = unsafe { std::slice::from_raw_parts(descs, count as usize) };
        let mut seen = Vec::new();
        let mut each = Vec::with_capacity(all.len());
        for d in all {
            // SAFETY: as above.
            let g = unsafe { geometries(&d.desc.inputs) };
            seen.extend(g.iter().filter_map(|g| match g {
                Geometry::Triangles(g) => Some((g.vertex_format, g.index_format)),
                Geometry::Aabbs(_) => None,
            }));
            each.push((d.desc, g, d.postbuild_count));
        }
        tally(|c, formats| {
            c.calls += 1;
            for (desc, g, postbuild) in &each {
                c.build(desc, g, *postbuild);
            }
            for f in seen {
                if !formats.contains(&f) && formats.len() < 32 {
                    formats.push(f);
                    tracing::info!(
                        vertex_format = f.0,
                        index_format = f.1,
                        "structure builder (VICTORY_BVH_PROBE): a bottom level's triangles in a format not seen before (DXGI numbers)"
                    );
                }
            }
        });
    }
    let original = ORIGINAL[0].load(Ordering::Acquire);
    // SAFETY: the DLL's export of this signature, bound before the title ran.
    let f: BuildFn = unsafe { std::mem::transmute::<usize, BuildFn>(original) };
    f(this, list, count, descs)
}

extern "system" fn copy(this: usize, list: usize, dest: u64, source: u64, mode: u32) {
    tally(|c, _| c.copies[(mode as usize).min(2)] += 1);
    let original = ORIGINAL[1].load(Ordering::Acquire);
    // SAFETY: as in `build`.
    let f: CopyFn = unsafe { std::mem::transmute::<usize, CopyFn>(original) };
    f(this, list, dest, source, mode)
}

extern "system" fn rehydrate(this: usize, list: usize, count: u32, descs: *const BuildDesc, sizes: *const u64) -> i32 {
    tally(|c, _| {
        c.rehydrate_calls += 1;
        c.rehydrated += u64::from(count);
    });
    let original = ORIGINAL[2].load(Ordering::Acquire);
    // SAFETY: as in `build`.
    let f: RehydrateFn = unsafe { std::mem::transmute::<usize, RehydrateFn>(original) };
    f(this, list, count, descs, sizes)
}

/// Shared selection for named imports and named lookups of title exports.
pub(crate) fn wrap_export(dll: &str, name: &str, address: usize) -> usize {
    if address == 0 || !dll.eq_ignore_ascii_case(BUILDER_DLL) {
        return address;
    }
    // The probe counts the title's original arguments, then calls the
    // size guard, which in turn calls the DLL.
    #[cfg(windows)]
    let address = victory_gpu::dxr::hook(name, address).unwrap_or(address);
    if !on() {
        return address;
    }
    let Some(i) = NAMES.iter().position(|n| *n == name) else {
        return address;
    };
    ORIGINAL[i].store(address, Ordering::Release);
    tracing::info!(export = name, "structure builder (VICTORY_BVH_PROBE): the title's calls of this export are counted");
    match i {
        0 => build as BuildFn as usize,
        1 => copy as CopyFn as usize,
        _ => rehydrate as RehydrateFn as usize,
    }
}

/// Applies the builder's size guard and probe to imports from title DLLs.
pub struct BuilderWatch<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for BuilderWatch<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap_export(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangles(index_format: u32, index_count: u32, vertex_count: u32) -> TrianglesDesc {
        TrianglesDesc {
            transform: 0,
            index_format,
            vertex_format: 6,
            index_count,
            vertex_count,
            index_buffer: 0,
            vertex_start: 0,
            vertex_stride: 12,
        }
    }

    fn desc(kind: u32, flags: u32, count: u32, dest: u64, source: u64) -> BuildDesc {
        BuildDesc {
            dest,
            inputs: Inputs { kind, flags, count, layout: 0, descs: 0 },
            source,
            scratch: 0,
        }
    }

    #[test]
    fn builds_are_counted_by_level_and_kind() {
        let mut c = Counts::default();
        // A bottom level of two geometries, one indexed (R16), one not.
        let g = [
            Geometry::Triangles(triangles(57, 300, 50)),
            Geometry::Triangles(triangles(NO_INDICES, 0, 30)),
        ];
        c.build(&desc(1, ALLOW_UPDATE | FAST_TRACE, 2, 0x100, 0), &g, 1);
        // Its refit in place, and one from another structure.
        c.build(&desc(1, ALLOW_UPDATE | PERFORM_UPDATE, 2, 0x100, 0x100), &g, 0);
        c.build(&desc(1, PERFORM_UPDATE | FAST_BUILD, 1, 0x200, 0x300), &g[..1], 0);
        // A top level of 40 instances.
        c.build(&desc(TOP, FAST_BUILD, 40, 0x400, 0), &[], 0);
        assert_eq!((c.bottom, c.bottom_refits, c.top, c.top_refits), (1, 2, 1, 0));
        assert_eq!(c.refits_elsewhere, 1);
        assert_eq!(c.geometries, 5);
        assert_eq!(c.triangles, 110 + 110 + 100);
        assert_eq!(c.refit_triangles, 210);
        assert_eq!(c.instances, 40);
        assert_eq!(c.largest, 110);
        assert_eq!((c.allow_update, c.fast_trace, c.fast_build, c.postbuild), (2, 1, 2, 1));
        let text = line(&c, 2.0);
        assert!(text.contains("bottom levels 0.5 built and 1.0 refitted"), "{text}");
        assert!(text.contains("20 instances"), "{text}");
    }

    #[test]
    fn geometry_descriptions_are_read_in_both_layouts() {
        let native = |count| GeometryDesc {
            kind: TRIANGLES,
            flags: 0,
            data: GeometryData { triangles: triangles(57, count, count) },
        };
        let g = [native(3), native(6)];
        let mut i = Inputs { kind: 1, flags: 0, count: 2, layout: 0, descs: g.as_ptr() as u64 };
        // SAFETY: pointers to live descriptions.
        assert_eq!(unsafe { geometries(&i) }.len(), 2);
        let pointers = [&g[1] as *const GeometryDesc, std::ptr::null()];
        i.layout = 1;
        i.descs = pointers.as_ptr() as u64;
        // SAFETY: as above; the null one is skipped.
        let read = unsafe { geometries(&i) };
        assert_eq!(read.len(), 1);
        assert!(matches!(&read[0], Geometry::Triangles(g) if g.index_count == 6));
        // A top level's are instance descriptions on the card: not read.
        i.kind = TOP;
        // SAFETY: not read.
        assert!(unsafe { geometries(&i) }.is_empty());
    }

    #[test]
    fn aabb_geometries_only_read_the_initialized_union_member() {
        let mut raw = [const { std::mem::MaybeUninit::<GeometryDesc>::uninit() }; 2];
        let first = raw[0].as_mut_ptr();
        let second = raw[1].as_mut_ptr();
        // SAFETY: initialize just the native tag, flags and active AABB
        // member. An unknown tag has no member that the probe can read.
        unsafe {
            (&raw mut (*first).kind).write(AABBS);
            (&raw mut (*first).flags).write(0);
            (&raw mut (*first).data.aabbs).write(AabbsDesc { count: 42, start: 0x4000, stride: 24 });
            (&raw mut (*second).kind).write(99);
            (&raw mut (*second).flags).write(0);
        }
        let pointers = [first, second, std::ptr::null_mut()];
        for (layout, count, descs) in [(0, 2, first as u64), (1, 3, pointers.as_ptr() as u64)] {
            let mut build = desc(1, 0, count, 0x100, 0);
            build.inputs.layout = layout;
            build.inputs.descs = descs;
            // SAFETY: the supplied records remain live for the snapshot.
            let read = unsafe { geometries(&build.inputs) };
            assert!(matches!(&read[..], [Geometry::Aabbs(g)] if g.count == 42));
            let mut counts = Counts::default();
            counts.build(&build, &read, 0);
            assert_eq!((counts.aabbs, counts.triangles), (42, 0));
        }
    }

    #[test]
    fn only_the_builders_entry_points_are_wrapped() {
        assert_eq!(wrap_export("Other.dll", NAMES[0], 0x1234), 0x1234);
        assert_eq!(wrap_export(BUILDER_DLL, "?Other@@", 0x1234), 0x1234);
        assert_eq!(wrap_export(BUILDER_DLL, NAMES[0], 0), 0);
    }

    #[test]
    fn named_title_imports_put_the_probe_outside_the_size_guard() {
        struct Export(Resolution);
        impl ImportResolver for Export {
            fn resolve(&self, _: &str, _: &ImportSymbol) -> Resolution {
                self.0
            }
        }
        extern "system" fn real(_: usize, _: usize, _: u32, _: *const BatchedDesc2) {}
        let raw = real as BuildFn as usize;
        #[cfg(windows)]
        let guarded = victory_gpu::dxr::hook(NAMES[0], raw).unwrap_or(raw);
        #[cfg(not(windows))]
        let guarded = raw;
        let title = |address| Resolution::Found {
            address,
            provenance: Provenance::Title,
        };
        let symbol = ImportSymbol::Name {
            hint: 0,
            name: NAMES[0].into(),
        };
        let exports = Export(title(raw));
        let resolver = BuilderWatch { inner: &exports };
        let wrapped = resolver.resolve("xboxBVHBuilder.DLL", &symbol);
        if on() {
            assert_eq!(wrapped, title(build as BuildFn as usize));
            assert_eq!(ORIGINAL[0].load(Ordering::Acquire), guarded);
        } else {
            assert_eq!(wrapped, title(guarded));
        }
        assert_eq!(
            resolver.resolve(BUILDER_DLL, &ImportSymbol::Ordinal(1)),
            title(raw)
        );
        let host = Resolution::Found {
            address: raw,
            provenance: Provenance::Host,
        };
        assert_eq!(
            BuilderWatch { inner: &Export(host) }.resolve(BUILDER_DLL, &symbol),
            host
        );
    }
}
