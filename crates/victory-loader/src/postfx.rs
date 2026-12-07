//! Live post-processing toggles in the title's PostFX subsystem:
//! **Vignette** (`VICTORY_VIGNETTE`) and **Depth of Field** (`VICTORY_DOF`),
//! both on by default and switchable live from the in-game F1 overlay.
//!
//! What the title does (`game_scarlett_master.exe` 1.0.2.1, image offsets):
//!
//! - **Vignette** (2 coordinated hooks):
//!   1. `+0x67e110` (`Vignette::UploadCbv(slot_info, out_cbv, in)`): called at
//!      all 5 PostFX CBV sites in `PostFX::Render` (`+0x17bf580`, `+0x17bf983`,
//!      `+0x17bffc6`, `+0x17bffdd`, `+0x17c1846`) and `+0x11911a`. When off,
//!      writes the title's clean OFF 64-byte CBV (`center = 0.5`, `scale = 2.0`,
//!      `color = 0`, `intensity = 0`, `extra_hdr_term = 0` — bypassing the
//!      `FUN_141d992d0() * 0.1` write at `out_cbv + 0x38` — `rot = identity`,
//!      `r_in^2 = 1e-10`, `r_out^2 = 1.0`) and returns immediately without
//!      binding any vignette texture SRV.
//!   2. `+0x67e270` (`Vignette::PackParams(out, in)`): also called by UI /
//!      overlay vignette (`+0x290d940`). When off, tail-jumps straight to the
//!      title's own OFF vignette initializer (`+0x67e3d0`, `FUN_14067e3d0(out)`)
//!      so `texture = NULL`, `intensity = 0`, and `scale = 2.0` cleanly.
//! - **Depth of Field** (5 coordinated hooks):
//!   1. `+0x983660` (`DoF::Update(dof_obj, ctx)`): the heap-allocated DoF
//!      object (`+0x9e24e70`) stores its configured mode at `+0xa4`, active
//!      mode at `+0x1b8`, and per-frame prepared flag at `+0x278`. Clearing
//!      both when off (and restoring `+0x1b8` from `+0xa4` when on) disables
//!      every Bokeh/Adaptive/Simple DoF gate (`+0x17bde15`, `+0x17bdff2`,
//!      `+0x17be48a`, `+0x1fb3c60`, `+0x28fe780`, `+0x28ead60`, `+0x32a2cd0`,
//!      `+0x45129c0`).
//!   2. `+0x1fb3ee0` (`DoF::ComputeFocusRange(in, ctx, out_near, out_far, out_active)`):
//!      computes thin-lens near/far focus planes independently of `+0x1b8`.
//!      When off, zeroes `*out_near`, `*out_far`, and `*out_active` and returns.
//!   3. `+0x9d8300` (`DoF::PushFocusPlanes(in, out_flag, state, ctx)`):
//!      pushes thin-lens focus planes to `DAT_149aae570` independently of
//!      `+0x1b8`. When off, clears `rcx` (`in = NULL`) so the title executes
//!      its own built-in reset-and-return path (`+0x9d8440`).
//!   4. `+0x1fb3dd0` (`DoF::IsBokehEnabled()`): direct render-thread gate in
//!      `PostFX::Render` (`+0x17bddf1`) reading `*(DAT_147b943c8 + 0x179)`.
//!      Returns `0` immediately when off.
//!   5. `+0x9d8420` (`DoF::IsFocusPlanesEnabled()`): gate reading
//!      `*(DAT_147b943c8 + 0x17a)` for focus-plane DoF. Returns `0` immediately
//!      when off.
//!
//! The title's **aim and speed vignette** (`VICTORY_AIM_VIGNETTE=0`,
//! [`apply_aim_vignette_asked`]) is not a hook: the exposure spot meter at
//! `title+0x49_6970` applies two blocks by the camera's state (aiming,
//! moving fast), each bringing a black vignette and moving the exact spot the
//! exposure is metered on. Both are skipped by turning the `jne rel8` ahead of
//! each into a `jmp rel8` with the same displacement, so the exposure stays as
//! it is too.
//!
//! Every site's instruction prefix is verified against expected bytes before
//! patching; another build of the title is left alone and logged.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub use crate::title_quality::Patched;

/// Live flags read directly by the installed x86-64 trampolines (`1` = on, `0` = off).
static VIGNETTE_ENABLED: AtomicBool = AtomicBool::new(true);
static DOF_ENABLED: AtomicBool = AtomicBool::new(true);

/// Clean OFF 64-byte vignette shader CBV matching `FUN_14067e3d0` -> `FUN_14067e110`
/// with `intensity = 0.0`, `color = (0, 0, 0)`, and `cbv[0x38] = 0.0`.
#[repr(C, align(16))]
struct OffVignetteCbv([u32; 16]);

static OFF_VIGNETTE_CBV: OffVignetteCbv = OffVignetteCbv([
    // +0x00: center.xy = (0.5, 0.5), scale.xy = (2.0, 2.0)
    0x3f00_0000, 0x3f00_0000, 0x4000_0000, 0x4000_0000,
    // +0x10: color.rgb = (0, 0, 0), intensity = 0.0
    0x0000_0000, 0x0000_0000, 0x0000_0000, 0x0000_0000,
    // +0x20: 2x2 rotation = identity (1, 0, 0, 1)
    0x3f80_0000, 0x0000_0000, 0x0000_0000, 0x3f80_0000,
    // +0x30: r_in^2 = 1e-10, r_out^2-r_in^2 = 1.0, extra = 0.0, inv_span = 1.0
    0x2edb_e6ff, 0x3f80_0000, 0x0000_0000, 0x3f80_0000,
]);

/// Updates the live Vignette flag (takes effect on the next frame).
pub fn set_vignette(on: bool) {
    let prev = VIGNETTE_ENABLED.swap(on, Relaxed);
    if prev != on {
        tracing::info!(enabled = on, "postfx: live vignette state updated");
    }
}

/// Updates the live Depth of Field flag (takes effect on the next frame).
pub fn set_dof(on: bool) {
    let prev = DOF_ENABLED.swap(on, Relaxed);
    if prev != on {
        tracing::info!(enabled = on, "postfx: live depth of field state updated");
    }
}

/// Where the PostFX sites live and their expected bytes.
pub struct Layout {
    pub vignette_cbv_at: usize,
    pub vignette_cbv_head: &'static [u8],
    pub vignette_at: usize,
    pub vignette_head: &'static [u8],
    pub vignette_off_init_at: usize,
    pub dof_at: usize,
    pub dof_head: &'static [u8],
    pub dof_range_at: usize,
    pub dof_range_head: &'static [u8],
    pub dof_focus_at: usize,
    pub dof_focus_head: &'static [u8],
    pub dof_bokeh_gate_at: usize,
    pub dof_bokeh_gate_head: &'static [u8],
    pub dof_focus_gate_at: usize,
    pub dof_focus_gate_head: &'static [u8],
    pub dof_renderer_ptr_at: usize,
}

/// First 10 bytes of `+0x67e110`: `push rsi ; push rdi ; push rbx ; sub rsp, 0xa0`.
pub const VIGNETTE_CBV_PROLOGUE: [u8; 10] = [0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00];

/// First 7 bytes of `+0x67e270`: `push rsi ; push rdi ; push rbx ; sub rsp, 0x60`.
pub const VIGNETTE_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x60];

/// First 7 bytes of `+0x983660`: `push rsi ; push rdi ; push rbx ; sub rsp, 0x20`.
pub const DOF_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];

/// First 7 bytes of `+0x1fb3ee0`: `push r15 ; push r14 ; push rsi ; push rdi ; push rbx`.
pub const DOF_RANGE_PROLOGUE: [u8; 7] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53];

/// First 5 bytes of `+0x9d8300`: `push r14 ; push rsi ; push rdi ; push rbx`.
pub const DOF_FOCUS_PROLOGUE: [u8; 5] = [0x41, 0x56, 0x56, 0x57, 0x53];

/// First 7 bytes of `+0x1fb3dd0` & `+0x9d8420`: `mov rax, qword ptr [rip + disp32]` (7 bytes).
pub const DOF_GATE_PROLOGUE_LEN: usize = 7;

/// `game_scarlett_master.exe` 1.0.2.1.
pub const TITLE: Layout = Layout {
    // push rsi ; push rdi ; push rbx ; sub rsp, 0xa0 ; vmovaps [rsp+90h], xmm7
    vignette_cbv_at: 0x67_e110,
    vignette_cbv_head: &[
        0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0xc5, 0xf8, 0x29, 0xbc, 0x24, 0x90,
    ],
    // push rsi ; push rdi ; push rbx ; sub rsp, 60h ; vmovaps [rsp+50h], xmm9 ; vmovaps ...
    vignette_at: 0x67_e270,
    vignette_head: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x60, 0xc5, 0x78, 0x29, 0x4c, 0x24, 0x50, 0xc5, 0x78, 0x29,
    ],
    // FUN_14067e3d0(out): initializes clean OFF vignette struct with texture = NULL.
    vignette_off_init_at: 0x67_e3d0,
    // push rsi ; push rdi ; push rbx ; sub rsp, 20h ; mov ebx, [rcx+1b8h] ;
    // mov rsi, rcx ; mov rdi, rdx ; mov ecx, ebx ; call +0x6170 ; test al, al ; jz +0x1f
    dof_at: 0x98_3660,
    dof_head: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x8b, 0x99, 0xb8, 0x01, 0x00, 0x00, 0x48, 0x89, 0xce, 0x48, 0x89,
        0xd7, 0x89, 0xd9, 0xe8, 0xf6, 0x2a, 0x68, 0xff, 0x84, 0xc0, 0x74, 0x1f,
    ],
    // push r15 ; push r14 ; push rsi ; push rdi ; push rbx ; sub rsp, 20h ; mov rax, [rip+...]
    dof_range_at: 0x1fb_3ee0,
    dof_range_head: &[
        0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x05, 0x7e, 0x86,
    ],
    // push r14 ; push rsi ; push rdi ; push rbx ; sub rsp, 78h ; vmovaps [rsp+60h], xmm7 ; ...
    dof_focus_at: 0x9d_8300,
    dof_focus_head: &[
        0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x78, 0xc5, 0xf8, 0x29, 0x7c, 0x24, 0x60, 0xc5,
    ],
    // mov rax, [rip+0x05be05f1] (DAT_147b943c8) ; mov cl, [rax+0x179] ; jmp +0x5970
    dof_bokeh_gate_at: 0x1fb_3dd0,
    dof_bokeh_gate_head: &[
        0x48, 0x8b, 0x05, 0xf1, 0x05, 0xbe, 0x05, 0x8a, 0x88, 0x79, 0x01, 0x00, 0x00, 0xe9, 0x8e, 0x1b,
    ],
    // mov rax, [rip+0x071bbfa1] (DAT_147b943c8) ; mov cl, [rax+0x17a] ; jmp +0x5970
    dof_focus_gate_at: 0x9d_8420,
    dof_focus_gate_head: &[
        0x48, 0x8b, 0x05, 0xa1, 0xbf, 0x1b, 0x07, 0x8a, 0x88, 0x7a, 0x01, 0x00, 0x00, 0xe9, 0x3e, 0xd5,
    ],
    // DAT_147b943c8: DoF renderer singleton pointer.
    dof_renderer_ptr_at: 0x7b9_43c8,
};

fn rel(end: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i64 - end as i64).ok()?.to_le_bytes())
}

/// The two blocks the exposure spot meter enters when aiming
/// (`SPOTMETER_aiming`) and moving fast (`SPOTMETER_fast` / `_vignettefix`):
/// each guard's offset in the image and its bytes, ending in the `jne rel8`
/// (`75 xx`) that skips its block. `game_scarlett_master.exe` 1.0.2.1.
pub const AIM_VIGNETTE_GUARDS: [(usize, &[u8]); 2] = [(0x49_6aaf, &AIM_GUARD_AIM), (0x49_6b47, &AIM_GUARD_FAST)];

/// First 9 bytes of `+0x49_6aaf`: `cmp byte ptr [rip+7700FF6h], 1 ; jne +27h`.
const AIM_GUARD_AIM: [u8; 9] = [0x80, 0x3d, 0xf6, 0x0f, 0x70, 0x07, 0x01, 0x75, 0x27];

/// First 12 bytes of `+0x49_6b47`:
/// `test al, 40h ; sete cl ; or cl, bl ; test cl, 1 ; jne +43h`.
const AIM_GUARD_FAST: [u8; 12] = [0xa8, 0x40, 0x0f, 0x94, 0xc1, 0x08, 0xd9, 0xf6, 0xc1, 0x01, 0x75, 0x43];

/// The offsets in the image of the two guards' `jne rel8`.
pub const AIM_VIGNETTE_JUMPS: [usize; 2] = [0x49_6ab6, 0x49_6b51];

/// The `jmp rel8` a guard's `jne rel8` becomes: the same displacement, over
/// the block either way. `None` if the bytes do not end in a short forward
/// `jne` (then they are not the guard looked for).
fn aim_vignette_jump(bytes: &[u8]) -> Option<[u8; 2]> {
    let tail = bytes.get(bytes.len().checked_sub(2)?..)?;
    let &[jne, displacement] = tail else { return None };
    (jne == 0x75 && displacement < 0x80).then_some([0xeb, displacement])
}

/// Whether `VICTORY_AIM_VIGNETTE` asks to leave the aim/speed vignette out:
/// `0`, `off`, `false` or `no`; anything else (or unset) keeps the title's
/// own look.
fn aim_vignette_off(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

/// Trampoline for `Vignette::UploadCbv` (`+0x67e110`, `(slot_info, out_cbv, in)`):
/// when `*flag_ptr == 0`, writes the clean 64-byte `OFF_VIGNETTE_CBV` to `[rdx]`
/// (intensity = 0, color = 0, extra = 0, no SRV texture bind) and returns;
/// otherwise runs the displaced 10-byte prologue and jumps to `site + 10`.
fn vignette_cbv_stub(stub_at: usize, site: usize, flag_ptr: usize, off_cbv_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(110);
    // 0..10: mov rax, imm64 (flag_ptr)
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (filled below)
    code.extend([0x75, 0x00]);
    let jne_disp_at = code.len() - 1;
    // mov r10, imm64 (off_cbv_ptr)
    code.extend([0x49, 0xba]);
    code.extend((off_cbv_ptr as u64).to_le_bytes());
    // Copy 8 qwords (64 bytes) from [r10 + off] to [rdx + off] using volatile rax.
    for i in 0..8u8 {
        let off = i * 8;
        if off == 0 {
            // mov rax, [r10] ; mov [rdx], rax
            code.extend([0x49, 0x8b, 0x02, 0x48, 0x89, 0x02]);
        } else {
            // mov rax, [r10 + disp8] ; mov [rdx + disp8], rax
            code.extend([0x49, 0x8b, 0x42, off, 0x48, 0x89, 0x42, off]);
        }
    }
    // ret
    code.push(0xc3);
    let orig_at = code.len();
    code[jne_disp_at] = u8::try_from(orig_at - (jne_disp_at + 1)).ok()?;
    // (.orig): push rsi ; push rdi ; push rbx ; sub rsp, 0xa0
    code.extend(VIGNETTE_CBV_PROLOGUE);
    // jmp site + 10
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + VIGNETTE_CBV_PROLOGUE.len())?);
    Some(code)
}

/// Trampoline for `Vignette::PackParams` (`+0x67e270`, `(out, in)`):
/// when `*flag_ptr == 0`, tail-jumps straight to `off_init_at` (`FUN_14067e3d0(out)`)
/// so `out` gets clean OFF defaults (`texture = NULL`, `intensity = 0`, `scale = 2.0`);
/// otherwise runs the displaced 7-byte prologue and jumps to `site + 7`.
fn vignette_stub(stub_at: usize, site: usize, flag_ptr: usize, off_init_at: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(32);
    // 0..10: mov rax, imm64 (flag_ptr)
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+5 -> offset 20)
    code.extend([0x75, 0x05]);
    // 15..20: jmp off_init_at (`FUN_14067e3d0(rcx)`)
    code.push(0xe9);
    let off_end = stub_at + code.len() + 4;
    code.extend(rel(off_end, off_init_at)?);
    // 20..27 (.orig): push rsi ; push rdi ; push rbx ; sub rsp, 0x60
    code.extend(VIGNETTE_PROLOGUE);
    // 27..32: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + VIGNETTE_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 32);
    Some(code)
}

/// Trampoline for `DoF::Update` (`+0x983660`):
/// reads `*flag_ptr`; when off, clears `[rcx + 0x278]` (prepared flag) and
/// writes `0` to `[rcx + 0x1b8]` (active mode); when on, restores `[rcx + 0x1b8]`
/// from `[rcx + 0xa4]` (configured mode); then runs the displaced 7-byte
/// prologue and jumps to `site + 7`.
fn dof_stub(stub_at: usize, site: usize, flag_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(53);
    // 0..10: mov rax, imm64
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: xor r10d, r10d
    code.extend([0x45, 0x31, 0xd2]);
    // 13..16: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 16..18: jne .on (+9 -> offset 27)
    code.extend([0x75, 0x09]);
    // 18..25: mov byte ptr [rcx + 0x278], 0
    code.extend([0xc6, 0x81, 0x78, 0x02, 0x00, 0x00, 0x00]);
    // 25..27: jmp .store (+7 -> offset 34)
    code.extend([0xeb, 0x07]);
    // 27..34 (.on): mov r10d, dword ptr [rcx + 0xa4]
    code.extend([0x44, 0x8b, 0x91, 0xa4, 0x00, 0x00, 0x00]);
    // 34..41 (.store): mov dword ptr [rcx + 0x1b8], r10d
    code.extend([0x44, 0x89, 0x91, 0xb8, 0x01, 0x00, 0x00]);
    // 41..48: push rsi ; push rdi ; push rbx ; sub rsp, 0x20
    code.extend(DOF_PROLOGUE);
    // 48..53: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 53);
    Some(code)
}

/// Trampoline for `DoF::ComputeFocusRange` (`+0x1fb3ee0`):
/// when `*flag_ptr == 0`, clears `*r8 = 0`, `*r9 = 0`, and `*(u8*)[rsp + 0x28] = 0`
/// and returns immediately; otherwise runs the displaced 7-byte prologue and
/// jumps to `site + 7`.
fn dof_range_stub(stub_at: usize, site: usize, flag_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(65);
    // 0..10: mov rax, imm64
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+38 -> offset 53)
    code.extend([0x75, 0x26]);
    // 15..18: test r8, r8
    code.extend([0x4d, 0x85, 0xc0]);
    // 18..20: jz +7 -> offset 27
    code.extend([0x74, 0x07]);
    // 20..27: mov dword ptr [r8], 0
    code.extend([0x41, 0xc7, 0x00, 0x00, 0x00, 0x00, 0x00]);
    // 27..30: test r9, r9
    code.extend([0x4d, 0x85, 0xc9]);
    // 30..32: jz +7 -> offset 39
    code.extend([0x74, 0x07]);
    // 32..39: mov dword ptr [r9], 0
    code.extend([0x41, 0xc7, 0x01, 0x00, 0x00, 0x00, 0x00]);
    // 39..44: mov rax, qword ptr [rsp + 0x28]
    code.extend([0x48, 0x8b, 0x44, 0x24, 0x28]);
    // 44..47: test rax, rax
    code.extend([0x48, 0x85, 0xc0]);
    // 47..49: jz +3 -> offset 52
    code.extend([0x74, 0x03]);
    // 49..52: mov byte ptr [rax], 0
    code.extend([0xc6, 0x00, 0x00]);
    // 52..53: ret
    code.push(0xc3);
    // 53..60 (.orig): push r15 ; push r14 ; push rsi ; push rdi ; push rbx
    code.extend(DOF_RANGE_PROLOGUE);
    // 60..65: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_RANGE_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 65);
    Some(code)
}

/// Trampoline for `DoF::PushFocusPlanes` (`+0x9d8300`):
/// when `*flag_ptr == 0`, clears `rcx` (`param_1 = NULL`) so the function takes
/// its built-in reset-and-return path without pushing focus planes; then runs
/// the displaced 5-byte prologue and jumps to `site + 5`.
fn dof_focus_stub(stub_at: usize, site: usize, flag_ptr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(27);
    // 0..10: mov rax, imm64
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+2 -> offset 17)
    code.extend([0x75, 0x02]);
    // 15..17: xor ecx, ecx
    code.extend([0x31, 0xc9]);
    // 17..22 (.orig): push r14 ; push rsi ; push rdi ; push rbx
    code.extend(DOF_FOCUS_PROLOGUE);
    // 22..27: jmp site + 5
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_FOCUS_PROLOGUE.len())?);
    debug_assert_eq!(code.len(), 27);
    Some(code)
}

/// Trampoline for `DoF::IsBokehEnabled` (`+0x1fb3dd0`) and
/// `DoF::IsFocusPlanesEnabled` (`+0x9d8420`):
/// both start with the 7-byte RIP-relative load `mov rax, [DAT_147b943c8]`.
/// When `*flag_ptr == 0`, returns `0` immediately; otherwise loads
/// `*(u64*)renderer_ptr_addr` into `rax` and jumps to `site + 7`.
fn dof_gate_stub(stub_at: usize, site: usize, flag_ptr: usize, renderer_ptr_addr: usize) -> Option<Vec<u8>> {
    let mut code = Vec::with_capacity(36);
    // 0..10: mov rax, imm64 (flag_ptr)
    code.extend([0x48, 0xb8]);
    code.extend((flag_ptr as u64).to_le_bytes());
    // 10..13: cmp byte ptr [rax], 0
    code.extend([0x80, 0x38, 0x00]);
    // 13..15: jne .orig (+3 -> offset 18)
    code.extend([0x75, 0x03]);
    // 15..17: xor eax, eax
    code.extend([0x31, 0xc0]);
    // 17..18: ret
    code.push(0xc3);
    // 18..28 (.orig): mov rax, imm64 (renderer_ptr_addr)
    code.extend([0x48, 0xb8]);
    code.extend((renderer_ptr_addr as u64).to_le_bytes());
    // 28..31: mov rax, qword ptr [rax]
    code.extend([0x48, 0x8b, 0x00]);
    // 31..36: jmp site + 7
    code.push(0xe9);
    let jmp_end = stub_at + code.len() + 4;
    code.extend(rel(jmp_end, site + DOF_GATE_PROLOGUE_LEN)?);
    debug_assert_eq!(code.len(), 36);
    Some(code)
}

#[cfg(windows)]
unsafe fn install_one(
    base: usize,
    size: usize,
    at: usize,
    head: &[u8],
    prologue_len: usize,
    build: impl FnOnce(usize, usize) -> Option<Vec<u8>>,
) -> Patched {
    use crate::constant_ring::{matches, write_code};
    if prologue_len < 5 || head.len() < prologue_len {
        return Patched::Failed("the layout's prologue does not match");
    }
    // SAFETY: caller guarantees the image is mapped and idle.
    match unsafe { matches(base, size, at, head) } {
        Err(why) => return Patched::Failed(why),
        Ok(false) => return Patched::Differs,
        Ok(true) => {}
    }
    let site = base + at;
    let Some(stub_at) = crate::console_insn::near(site) else {
        return Patched::Failed("no room for code near the title's");
    };
    let (Some(code), Some(to_stub)) = (build(stub_at, site), rel(site + 5, stub_at)) else {
        return Patched::Failed("out of reach");
    };
    let mut jump = vec![0x90u8; prologue_len];
    jump[0] = 0xe9;
    jump[1..5].copy_from_slice(&to_stub);
    // SAFETY: fresh executable stub memory, then overwriting the verified prologue.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub_at as *mut u8, code.len());
        if let Err(why) = write_code(site, &jump) {
            return Patched::Failed(why);
        }
    }
    Patched::Done
}

/// Installs the PostFX live toggle hooks on the image at `base`, with initial
/// states `vignette` and `dof`.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn install(base: usize, size: usize, layout: &Layout, vignette: bool, dof: bool) -> (Patched, Patched) {
    VIGNETTE_ENABLED.store(vignette, Relaxed);
    DOF_ENABLED.store(dof, Relaxed);
    let vig_ptr = (&VIGNETTE_ENABLED as *const AtomicBool) as usize;
    let off_cbv_ptr = (&OFF_VIGNETTE_CBV as *const OffVignetteCbv) as usize;
    let dof_ptr = (&DOF_ENABLED as *const AtomicBool) as usize;
    let renderer_ptr_addr = base + layout.dof_renderer_ptr_at;
    let vig_off_init = base + layout.vignette_off_init_at;
    // SAFETY: as documented.
    let v_cbv = unsafe {
        install_one(base, size, layout.vignette_cbv_at, layout.vignette_cbv_head, VIGNETTE_CBV_PROLOGUE.len(), |stub, site| {
            vignette_cbv_stub(stub, site, vig_ptr, off_cbv_ptr)
        })
    };
    let v_pack = unsafe {
        install_one(base, size, layout.vignette_at, layout.vignette_head, VIGNETTE_PROLOGUE.len(), |stub, site| {
            vignette_stub(stub, site, vig_ptr, vig_off_init)
        })
    };
    let v = if v_cbv == Patched::Done && v_pack == Patched::Done {
        Patched::Done
    } else if v_pack == Patched::Done || v_cbv == Patched::Done {
        tracing::warn!(?v_cbv, ?v_pack, "postfx: secondary vignette hook did not install");
        Patched::Done
    } else {
        v_pack
    };
    let d_main = unsafe {
        install_one(base, size, layout.dof_at, layout.dof_head, DOF_PROLOGUE.len(), |stub, site| {
            dof_stub(stub, site, dof_ptr)
        })
    };
    let d_range = unsafe {
        install_one(base, size, layout.dof_range_at, layout.dof_range_head, DOF_RANGE_PROLOGUE.len(), |stub, site| {
            dof_range_stub(stub, site, dof_ptr)
        })
    };
    let d_focus = unsafe {
        install_one(base, size, layout.dof_focus_at, layout.dof_focus_head, DOF_FOCUS_PROLOGUE.len(), |stub, site| {
            dof_focus_stub(stub, site, dof_ptr)
        })
    };
    let d_bokeh_gate = unsafe {
        install_one(
            base,
            size,
            layout.dof_bokeh_gate_at,
            layout.dof_bokeh_gate_head,
            DOF_GATE_PROLOGUE_LEN,
            |stub, site| dof_gate_stub(stub, site, dof_ptr, renderer_ptr_addr),
        )
    };
    let d_focus_gate = unsafe {
        install_one(
            base,
            size,
            layout.dof_focus_gate_at,
            layout.dof_focus_gate_head,
            DOF_GATE_PROLOGUE_LEN,
            |stub, site| dof_gate_stub(stub, site, dof_ptr, renderer_ptr_addr),
        )
    };
    let d = if d_main == Patched::Done
        && d_range == Patched::Done
        && d_focus == Patched::Done
        && d_bokeh_gate == Patched::Done
        && d_focus_gate == Patched::Done
    {
        Patched::Done
    } else if d_main == Patched::Done {
        tracing::warn!(
            ?d_range,
            ?d_focus,
            ?d_bokeh_gate,
            ?d_focus_gate,
            "postfx: secondary DoF hooks did not all install"
        );
        Patched::Done
    } else {
        d_main
    };
    (v, d)
}

/// Leaves the title's aim and speed vignette out when `VICTORY_AIM_VIGNETTE`
/// asks (`0`/`off`/`false`/`no`): both guards in [`AIM_VIGNETTE_GUARDS`] are
/// compared before either is written, then each `jne rel8` becomes a
/// `jmp rel8` with the same displacement, and a failed second write puts the
/// first back. `None` when the switch keeps the title's own look.
///
/// Ported from gamingwithhomie/larp PR #591 `5a48d3c`
/// (`apps/larp/src/hooks.rs` `aim_vignette`; the guards are its table's for
/// build 1.0.2.1, GPL-3.0-or-later). The patches come from Darner (TrustNo1)
/// and ZiZc3's VI-Patch, per its notes.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_aim_vignette_asked(base: usize, size: usize) -> Option<Patched> {
    use crate::constant_ring::{matches, write_code};
    let value = std::env::var("VICTORY_AIM_VIGNETTE").ok();
    if !aim_vignette_off(value.as_deref()) {
        return None;
    }
    for &(at, bytes) in &AIM_VIGNETTE_GUARDS {
        // SAFETY: as the caller says.
        match unsafe { matches(base, size, at, bytes) } {
            Err(why) => {
                tracing::warn!(site = format_args!("{at:#x}"), why, "postfx: aim/speed vignette not left out");
                return Some(Patched::Failed(why));
            }
            Ok(false) => {
                tracing::warn!(
                    site = format_args!("{at:#x}"),
                    "postfx: aim/speed vignette not left out, bytes differ (another build?)"
                );
                return Some(Patched::Differs);
            }
            Ok(true) => {}
        }
    }
    let sites: Option<Vec<(usize, [u8; 2], [u8; 2])>> = AIM_VIGNETTE_GUARDS
        .iter()
        .map(|&(at, bytes)| {
            let jmp = aim_vignette_jump(bytes)?;
            let jne = [bytes[bytes.len() - 2], bytes[bytes.len() - 1]];
            Some((base + at + bytes.len() - 2, jne, jmp))
        })
        .collect();
    let Some(sites) = sites else {
        return Some(Patched::Failed("the aim vignette's guard does not end in a short jne"));
    };
    for (n, &(at, _jne, jmp)) in sites.iter().enumerate() {
        // SAFETY: the guard's already-compared bytes, inside the mapped image;
        // no thread runs it yet.
        if let Err(why) = unsafe { write_code(at, &jmp) } {
            for &(at, jne, _) in &sites[..n] {
                // SAFETY: as above, putting back what this function wrote.
                let _ = unsafe { write_code(at, &jne) };
            }
            tracing::warn!(why, "postfx: aim/speed vignette not left out");
            return Some(Patched::Failed(why));
        }
    }
    tracing::info!(
        aim = format_args!("{:#x}", AIM_VIGNETTE_JUMPS[0]),
        fast = format_args!("{:#x}", AIM_VIGNETTE_JUMPS[1]),
        "postfx: aim and speed vignette left out (VICTORY_AIM_VIGNETTE)"
    );
    Some(Patched::Done)
}

/// Installs the Vignette and Depth of Field hooks on the title image and logs
/// the result.
///
/// # Safety
/// Same as [`install`].
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize, vignette: bool, dof: bool) {
    // SAFETY: caller guarantees the image is mapped and idle.
    let (v, d) = unsafe { install(base, size, &TITLE, vignette, dof) };
    let report = |name: &str, site: usize, on: bool, res: Patched| match res {
        Patched::Done => {
            tracing::info!(
                site = format_args!("{site:#x}"),
                enabled = on,
                "postfx: {name} live toggle hook installed"
            );
        }
        Patched::Differs => {
            tracing::warn!(
                site = format_args!("{site:#x}"),
                "postfx: {name} not patched, bytes differ (another build?)"
            );
        }
        Patched::Failed(why) => {
            tracing::warn!(site = format_args!("{site:#x}"), why, "postfx: {name} not patched");
        }
    };
    report("vignette", TITLE.vignette_at, vignette, v);
    report("depth of field", TITLE.dof_at, dof, d);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_aim_vignette_guards_end_in_a_short_forward_jne() {
        assert_eq!(AIM_VIGNETTE_JUMPS, [0x49_6ab6, 0x49_6b51]);
        for ((offset, bytes), jump) in AIM_VIGNETTE_GUARDS.into_iter().zip(AIM_VIGNETTE_JUMPS) {
            assert_eq!(aim_vignette_jump(bytes), Some([0xeb, bytes[bytes.len() - 1]]));
            assert_eq!(bytes[bytes.len() - 2], 0x75, "a jne rel8");
            assert!(bytes[bytes.len() - 1] < 0x80, "a jump forward, over the block");
            assert_eq!(offset + bytes.len() - 2, jump);
        }
        // (anything not a short forward `jne` is not a guard)
        assert_eq!(aim_vignette_jump(&[0x75, 0x80]), None);
        assert_eq!(aim_vignette_jump(&[0x74, 0x20]), None);
        assert_eq!(aim_vignette_jump(&[0x75]), None);
    }

    #[test]
    fn the_aim_vignette_switch_keeps_the_titles_look_by_default() {
        assert!(!aim_vignette_off(None));
        for on in ["1", "on", "true", "yes", "", " "] {
            assert!(!aim_vignette_off(Some(on)), "{on:?}");
        }
        for off in ["0", "off", "OFF", "false", "no", " no "] {
            assert!(aim_vignette_off(Some(off)), "{off:?}");
        }
    }

    #[test]
    fn title_layout_matches_prologues() {
        assert!(TITLE.vignette_cbv_head.starts_with(&VIGNETTE_CBV_PROLOGUE));
        assert!(TITLE.vignette_head.starts_with(&VIGNETTE_PROLOGUE));
        assert!(TITLE.dof_head.starts_with(&DOF_PROLOGUE));
        assert!(TITLE.dof_range_head.starts_with(&DOF_RANGE_PROLOGUE));
        assert!(TITLE.dof_focus_head.starts_with(&DOF_FOCUS_PROLOGUE));
        // Confirm DoF's call target in DOF_HEAD resolves to +0x6170 (`IsDofActive`).
        let rel_call = i32::from_le_bytes(TITLE.dof_head[22..26].try_into().unwrap());
        assert_eq!((TITLE.dof_at + 26) as i64 + i64::from(rel_call), 0x6170);
        // Confirm both DoF gate RIP-relative loads resolve to `DAT_147b943c8`.
        let bokeh_disp = i32::from_le_bytes(TITLE.dof_bokeh_gate_head[3..7].try_into().unwrap());
        assert_eq!((TITLE.dof_bokeh_gate_at + 7) as i64 + i64::from(bokeh_disp), TITLE.dof_renderer_ptr_at as i64);
        let focus_disp = i32::from_le_bytes(TITLE.dof_focus_gate_head[3..7].try_into().unwrap());
        assert_eq!((TITLE.dof_focus_gate_at + 7) as i64 + i64::from(focus_disp), TITLE.dof_renderer_ptr_at as i64);
        // Confirm OFF_VIGNETTE_CBV is 16-byte aligned and 64 bytes.
        assert_eq!(std::mem::size_of::<OffVignetteCbv>(), 64);
        assert_eq!((&OFF_VIGNETTE_CBV as *const OffVignetteCbv as usize) % 16, 0);
    }

    #[test]
    fn stubs_encode_expected_targets() {
        let vc = vignette_cbv_stub(0x0800, 0x1800, 0x1234_5678, 0x2222_3333).unwrap();
        assert_eq!(&vc[2..10], &0x1234_5678u64.to_le_bytes());
        let vc_rel = i32::from_le_bytes(vc[vc.len() - 4..].try_into().unwrap());
        assert_eq!(0x0800 + vc.len() as i64 + i64::from(vc_rel), 0x180a);

        let v = vignette_stub(0x1000, 0x2000, 0x1234_5678, 0x2160).unwrap();
        assert_eq!(v.len(), 32);
        assert_eq!(&v[2..10], &0x1234_5678u64.to_le_bytes());
        let v_off_rel = i32::from_le_bytes(v[16..20].try_into().unwrap());
        assert_eq!(0x1000 + 20 + i64::from(v_off_rel), 0x2160);
        let v_rel = i32::from_le_bytes(v[28..32].try_into().unwrap());
        assert_eq!(0x1000 + 32 + i64::from(v_rel), 0x2007);

        let d = dof_stub(0x3000, 0x4000, 0x8765_4321).unwrap();
        assert_eq!(d.len(), 53);
        assert_eq!(&d[2..10], &0x8765_4321u64.to_le_bytes());
        let d_rel = i32::from_le_bytes(d[49..53].try_into().unwrap());
        assert_eq!(0x3000 + 53 + i64::from(d_rel), 0x4007);

        let r = dof_range_stub(0x5000, 0x6000, 0x1111_2222).unwrap();
        assert_eq!(r.len(), 65);
        assert_eq!(&r[2..10], &0x1111_2222u64.to_le_bytes());
        let r_rel = i32::from_le_bytes(r[61..65].try_into().unwrap());
        assert_eq!(0x5000 + 65 + i64::from(r_rel), 0x6007);

        let f = dof_focus_stub(0x7000, 0x8000, 0x3333_4444).unwrap();
        assert_eq!(f.len(), 27);
        assert_eq!(&f[2..10], &0x3333_4444u64.to_le_bytes());
        let f_rel = i32::from_le_bytes(f[23..27].try_into().unwrap());
        assert_eq!(0x7000 + 27 + i64::from(f_rel), 0x8005);

        let g = dof_gate_stub(0x9000, 0xa000, 0x5555_6666, 0x7777_8888).unwrap();
        assert_eq!(g.len(), 36);
        assert_eq!(&g[2..10], &0x5555_6666u64.to_le_bytes());
        assert_eq!(&g[20..28], &0x7777_8888u64.to_le_bytes());
        let g_rel = i32::from_le_bytes(g[32..36].try_into().unwrap());
        assert_eq!(0x9000 + 36 + i64::from(g_rel), 0xa007);
    }

    /// Executes all seven patched hooks live inside an RWX page to confirm both
    /// toggling off and toggling back on work cleanly with zero stack/register corruption.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn patched_postfx_hooks_toggle_live() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // Fake `Vignette::UploadCbv(slot_info, out_cbv, in)`: writes 0x3f800000 to `[rdx+0x1c]` and `[rdx+0x38]`.
        let mut fake_vig_cbv = VIGNETTE_CBV_PROLOGUE.to_vec();
        fake_vig_cbv.extend([
            0xc7, 0x42, 0x1c, 0x00, 0x00, 0x80, 0x3f, // mov dword [rdx+0x1c], 1.0f
            0xc7, 0x42, 0x38, 0x00, 0x00, 0x80, 0x3f, // mov dword [rdx+0x38], 1.0f
            0x48, 0x81, 0xc4, 0xa0, 0x00, 0x00, 0x00, // add rsp, 0xa0
            0x5b, 0x5f, 0x5e, 0xc3, // pop rbx ; pop rdi ; pop rsi ; ret
        ]);

        // Fake `Vignette::PackParams(out, in)`: copies `[rdx+0x30]` to `[rcx]` and sets `[rcx+0x50] = 1`.
        let mut fake_vig = VIGNETTE_PROLOGUE.to_vec();
        fake_vig.extend([
            0x8b, 0x42, 0x30, // mov eax, [rdx+0x30]
            0x89, 0x01, // mov [rcx], eax
            0x48, 0xc7, 0x41, 0x50, 0x01, 0x00, 0x00, 0x00, // mov qword [rcx+0x50], 1
            0x48, 0x83, 0xc4, 0x60, 0x5b, 0x5f, 0x5e, 0xc3,
        ]);

        // Fake `FUN_14067e3d0(out)`: sets `[rcx] = 0` and `[rcx+0x50] = 0` (texture = NULL).
        let fake_vig_off_init: [u8; 15] = [
            0xc7, 0x01, 0x00, 0x00, 0x00, 0x00, // mov dword [rcx], 0
            0x48, 0xc7, 0x41, 0x50, 0x00, 0x00, 0x00, 0x00, // mov qword [rcx+0x50], 0
            0xc3, // ret
        ];

        // Fake `DoF::Update(dof_obj, out_seen)`: writes `[rcx + 0x1b8]` to `[rdx]`.
        let mut fake_dof = DOF_PROLOGUE.to_vec();
        fake_dof.extend([0x8b, 0x81, 0xb8, 0x01, 0x00, 0x00, 0x89, 0x02, 0x48, 0x83, 0xc4, 0x20, 0x5b, 0x5f, 0x5e, 0xc3]);

        // Fake `DoF::ComputeFocusRange(in, ctx, out_near, out_far, out_active)`: writes 11, 22, 1.
        let mut fake_range = DOF_RANGE_PROLOGUE.to_vec();
        fake_range.extend([
            0x41, 0xc7, 0x00, 11, 0, 0, 0, 0x41, 0xc7, 0x01, 22, 0, 0, 0, 0x48, 0x8b, 0x44, 0x24, 0x50, 0xc6, 0x00,
            0x01, 0x5b, 0x5f, 0x5e, 0x41, 0x5e, 0x41, 0x5f, 0xc3,
        ]);

        // Fake `DoF::PushFocusPlanes(in, out_seen)`: writes 1 to `[rdx]` if `rcx != 0`, else 0.
        let mut fake_focus = DOF_FOCUS_PROLOGUE.to_vec();
        fake_focus.extend([0x31, 0xc0, 0x48, 0x85, 0xc9, 0x0f, 0x95, 0xc0, 0x88, 0x02, 0x5b, 0x5f, 0x5e, 0x41, 0x5e, 0xc3]);

        // Fake `DoF::IsBokehEnabled()` & `DoF::IsFocusPlanesEnabled()`:
        // 7-byte placeholder RIP-relative load + `movzx eax, byte ptr [rax + 0x179/0x17a] ; ret`.
        let fake_bokeh_gate: [u8; 15] = [
            0x48, 0x8b, 0x05, 0x00, 0x00, 0x00, 0x00, // placeholder 7-byte mov rax, [rip+0]
            0x0f, 0xb6, 0x80, 0x79, 0x01, 0x00, 0x00, // movzx eax, byte ptr [rax+0x179]
            0xc3, // ret
        ];
        let fake_focus_gate: [u8; 15] = [
            0x48, 0x8b, 0x05, 0x00, 0x00, 0x00, 0x00, // placeholder 7-byte mov rax, [rip+0]
            0x0f, 0xb6, 0x80, 0x7a, 0x01, 0x00, 0x00, // movzx eax, byte ptr [rax+0x17a]
            0xc3, // ret
        ];

        // SAFETY: self-owned RWX test page.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 0x4000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert_ne!(page, 0);
            let (cbv_at, vig_at, vig_off_at, dof_at, range_at, focus_at, bokeh_gate_at, focus_gate_at, renderer_ptr_at) =
                (0x100, 0x200, 0x280, 0x300, 0x400, 0x500, 0x600, 0x680, 0x700);
            std::ptr::copy_nonoverlapping(fake_vig_cbv.as_ptr(), (page + cbv_at) as *mut u8, fake_vig_cbv.len());
            std::ptr::copy_nonoverlapping(fake_vig.as_ptr(), (page + vig_at) as *mut u8, fake_vig.len());
            std::ptr::copy_nonoverlapping(fake_vig_off_init.as_ptr(), (page + vig_off_at) as *mut u8, fake_vig_off_init.len());
            std::ptr::copy_nonoverlapping(fake_dof.as_ptr(), (page + dof_at) as *mut u8, fake_dof.len());
            std::ptr::copy_nonoverlapping(fake_range.as_ptr(), (page + range_at) as *mut u8, fake_range.len());
            std::ptr::copy_nonoverlapping(fake_focus.as_ptr(), (page + focus_at) as *mut u8, fake_focus.len());
            std::ptr::copy_nonoverlapping(fake_bokeh_gate.as_ptr(), (page + bokeh_gate_at) as *mut u8, fake_bokeh_gate.len());
            std::ptr::copy_nonoverlapping(fake_focus_gate.as_ptr(), (page + focus_gate_at) as *mut u8, fake_focus_gate.len());

            let mut fake_renderer = [0u8; 0x200];
            fake_renderer[0x179] = 1;
            fake_renderer[0x17a] = 1;
            std::ptr::write((page + renderer_ptr_at) as *mut usize, fake_renderer.as_ptr() as usize);

            let layout = Layout {
                vignette_cbv_at: cbv_at,
                vignette_cbv_head: std::slice::from_raw_parts((page + cbv_at) as *const u8, fake_vig_cbv.len()),
                vignette_at: vig_at,
                vignette_head: std::slice::from_raw_parts((page + vig_at) as *const u8, fake_vig.len()),
                vignette_off_init_at: vig_off_at,
                dof_at,
                dof_head: std::slice::from_raw_parts((page + dof_at) as *const u8, fake_dof.len()),
                dof_range_at: range_at,
                dof_range_head: std::slice::from_raw_parts((page + range_at) as *const u8, fake_range.len()),
                dof_focus_at: focus_at,
                dof_focus_head: std::slice::from_raw_parts((page + focus_at) as *const u8, fake_focus.len()),
                dof_bokeh_gate_at: bokeh_gate_at,
                dof_bokeh_gate_head: std::slice::from_raw_parts((page + bokeh_gate_at) as *const u8, fake_bokeh_gate.len()),
                dof_focus_gate_at: focus_gate_at,
                dof_focus_gate_head: std::slice::from_raw_parts((page + focus_gate_at) as *const u8, fake_focus_gate.len()),
                dof_renderer_ptr_at: renderer_ptr_at,
            };
            assert_eq!(install(page, 0x4000, &layout, true, true), (Patched::Done, Patched::Done));

            // 1) Vignette::UploadCbv live toggle
            let cbv_fn: extern "system" fn(usize, *mut u32, usize) = std::mem::transmute(page + cbv_at);
            let mut out_cbv = [0xdead_beefu32; 16];
            cbv_fn(0, out_cbv.as_mut_ptr(), 0);
            assert_eq!((out_cbv[7], out_cbv[14]), (0x3f80_0000, 0x3f80_0000));
            set_vignette(false);
            cbv_fn(0, out_cbv.as_mut_ptr(), 0);
            assert_eq!(out_cbv, OFF_VIGNETTE_CBV.0);
            set_vignette(true);
            cbv_fn(0, out_cbv.as_mut_ptr(), 0);
            assert_eq!((out_cbv[7], out_cbv[14]), (0x3f80_0000, 0x3f80_0000));

            // 2) Vignette::PackParams live toggle (tail-jumps to OFF init with NULL texture)
            let vig_fn: extern "system" fn(*mut u8, *const u8) = std::mem::transmute(page + vig_at);
            let mut in_vig = [0u8; 64];
            in_vig[0x30..0x34].copy_from_slice(&0x3f80_0000u32.to_le_bytes());
            let mut out_vig = [0u8; 96];
            vig_fn(out_vig.as_mut_ptr(), in_vig.as_ptr());
            assert_eq!(u32::from_le_bytes(out_vig[0..4].try_into().unwrap()), 0x3f80_0000);
            assert_eq!(u64::from_le_bytes(out_vig[0x50..0x58].try_into().unwrap()), 1);
            set_vignette(false);
            vig_fn(out_vig.as_mut_ptr(), in_vig.as_ptr());
            assert_eq!(u32::from_le_bytes(out_vig[0..4].try_into().unwrap()), 0);
            assert_eq!(u64::from_le_bytes(out_vig[0x50..0x58].try_into().unwrap()), 0);
            set_vignette(true);
            vig_fn(out_vig.as_mut_ptr(), in_vig.as_ptr());
            assert_eq!(u32::from_le_bytes(out_vig[0..4].try_into().unwrap()), 0x3f80_0000);

            // 3) DoF::Update live toggle (including +0x278 prepared flag)
            let dof_fn: extern "system" fn(*mut u8, *mut u32) = std::mem::transmute(page + dof_at);
            let mut dof_obj = [0u8; 0x2a0];
            dof_obj[0xa4..0xa8].copy_from_slice(&2u32.to_le_bytes());
            dof_obj[0x1b8..0x1bc].copy_from_slice(&2u32.to_le_bytes());
            dof_obj[0x278] = 1;
            let mut seen = 99u32;
            dof_fn(dof_obj.as_mut_ptr(), &mut seen);
            assert_eq!((seen, dof_obj[0x278]), (2, 1));
            set_dof(false);
            dof_fn(dof_obj.as_mut_ptr(), &mut seen);
            assert_eq!((seen, dof_obj[0x278]), (0, 0));
            set_dof(true);
            dof_fn(dof_obj.as_mut_ptr(), &mut seen);
            assert_eq!(seen, 2);

            // 4) DoF::ComputeFocusRange live toggle
            let range_fn: extern "system" fn(usize, usize, *mut u32, *mut u32, *mut u8) =
                std::mem::transmute(page + range_at);
            let (mut near, mut far, mut active) = (0u32, 0u32, 0u8);
            range_fn(1, 2, &mut near, &mut far, &mut active);
            assert_eq!((near, far, active), (11, 22, 1));
            set_dof(false);
            range_fn(1, 2, &mut near, &mut far, &mut active);
            assert_eq!((near, far, active), (0, 0, 0));
            set_dof(true);
            range_fn(1, 2, &mut near, &mut far, &mut active);
            assert_eq!((near, far, active), (11, 22, 1));

            // 5) DoF::PushFocusPlanes live toggle
            let focus_fn: extern "system" fn(usize, *mut u8) = std::mem::transmute(page + focus_at);
            let mut pushed = 99u8;
            focus_fn(0x1234, &mut pushed);
            assert_eq!(pushed, 1);
            set_dof(false);
            focus_fn(0x1234, &mut pushed);
            assert_eq!(pushed, 0);
            set_dof(true);
            focus_fn(0x1234, &mut pushed);
            assert_eq!(pushed, 1);

            // 6 & 7) DoF::IsBokehEnabled & DoF::IsFocusPlanesEnabled gates
            let bokeh_gate_fn: extern "system" fn() -> u8 = std::mem::transmute(page + bokeh_gate_at);
            let focus_gate_fn: extern "system" fn() -> u8 = std::mem::transmute(page + focus_gate_at);
            assert_eq!((bokeh_gate_fn(), focus_gate_fn()), (1, 1));
            set_dof(false);
            assert_eq!((bokeh_gate_fn(), focus_gate_fn()), (0, 0));
            set_dof(true);
            assert_eq!((bokeh_gate_fn(), focus_gate_fn()), (1, 1));

            VirtualFree(page as *mut _, 0, MEM_RELEASE);
        }
    }
}
