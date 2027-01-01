//! Nearby x86-64 trampoline allocator, RIP-relative prologue relocation, and byte patching.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_FREE: u32 = 0x10000;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const ALLOC_GRANULARITY: usize = 0x10000; // 64 KiB
const TRAMP_PAGE_SIZE: usize = 0x1000; // 4 KiB
const MAX_REL32_DIST: isize = 0x7000_0000; // 1.75 GiB (well within +-2 GiB i32)

#[repr(C)]
#[derive(Default)]
struct MemoryBasicInformation {
    base_address: usize,
    allocation_base: usize,
    allocation_protect: u32,
    partition_id: u16,
    _pad0: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
    _pad1: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn VirtualAlloc(address: *const c_void, size: usize, alloc_type: u32, protect: u32) -> *mut c_void;
    fn VirtualProtect(address: *const c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn VirtualQuery(address: *const c_void, buffer: *mut MemoryBasicInformation, length: usize) -> usize;
}

pub struct TrampolineArena {
    base: usize,
    used: usize,
}

impl TrampolineArena {
    /// Allocates a 4 KiB RW page within +-1.75 GiB of `anchor` so all 32-bit RIP-relative
    /// displacements between `anchor..anchor+0x0C00_0000` and the arena fit in `i32`.
    pub fn near(anchor: usize) -> Result<Self, String> {
        let center = anchor.saturating_add(0x0500_0000) & !(ALLOC_GRANULARITY - 1);
        let min_addr = center.saturating_sub(MAX_REL32_DIST as usize).max(0x1000_0000);
        let max_addr = center.saturating_add(MAX_REL32_DIST as usize);

        let mut step = ALLOC_GRANULARITY;
        while step < (MAX_REL32_DIST as usize) {
            for candidate in [center.saturating_add(step), center.saturating_sub(step)] {
                if candidate < min_addr || candidate > max_addr {
                    continue;
                }
                let mut mbi = MemoryBasicInformation::default();
                let queried = unsafe {
                    VirtualQuery(
                        candidate as *const c_void,
                        &mut mbi,
                        std::mem::size_of::<MemoryBasicInformation>(),
                    )
                };
                if queried == 0 || mbi.state != MEM_FREE {
                    continue;
                }
                let aligned = (mbi.base_address + (ALLOC_GRANULARITY - 1)) & !(ALLOC_GRANULARITY - 1);
                let end = mbi.base_address.saturating_add(mbi.region_size);
                if aligned + TRAMP_PAGE_SIZE <= end
                    && (aligned as isize - center as isize).abs() < MAX_REL32_DIST
                {
                    let ptr = unsafe {
                        VirtualAlloc(
                            aligned as *const c_void,
                            TRAMP_PAGE_SIZE,
                            MEM_RESERVE | MEM_COMMIT,
                            PAGE_READWRITE,
                        )
                    };
                    if !ptr.is_null() {
                        return Ok(Self { base: ptr as usize, used: 0 });
                    }
                }
            }
            step += ALLOC_GRANULARITY;
        }
        Err(format!("no free 4 KiB page found near {anchor:#x}"))
    }

    fn alloc(&mut self, size: usize) -> Result<usize, String> {
        let aligned_used = (self.used + 15) & !15;
        if aligned_used + size > TRAMP_PAGE_SIZE {
            return Err("trampoline arena full".into());
        }
        let addr = self.base + aligned_used;
        self.used = aligned_used + size;
        Ok(addr)
    }

    /// Transitions the trampoline page from `PAGE_READWRITE` to `PAGE_EXECUTE_READ`
    /// and flushes the CPU instruction cache. Must be called BEFORE installing entry jumps.
    pub fn seal_executable(&self) -> Result<(), String> {
        let mut old = 0u32;
        let ok = unsafe {
            VirtualProtect(
                self.base as *const c_void,
                TRAMP_PAGE_SIZE,
                PAGE_EXECUTE_READ,
                &mut old,
            )
        };
        if ok == 0 {
            return Err("VirtualProtect(PAGE_EXECUTE_READ) failed on trampoline arena".into());
        }
        unsafe {
            FlushInstructionCache(GetCurrentProcess(), self.base as *const c_void, TRAMP_PAGE_SIZE);
        }
        Ok(())
    }
}

pub struct PreparedDetour {
    pub name: &'static str,
    pub target: usize,
    pub patch_bytes: Vec<u8>,
}

fn write_abs_jmp(dst: *mut u8, target: usize) {
    let mut buf = [0u8; 14];
    buf[0] = 0xFF;
    buf[1] = 0x25;
    buf[6..14].copy_from_slice(&(target as u64).to_le_bytes());
    unsafe {
        std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, 14);
    }
}

/// Verifies `target` starts with `expected_entry` (at least 5 bytes), builds the relocated
/// original-prologue trampoline and relay stub inside `arena`, stores the trampoline pointer
/// in `out_orig`, and returns the `E9 rel32 + NOPs` patch to apply once `arena` is sealed RX.
pub unsafe fn prepare_detour(
    arena: &mut TrampolineArena,
    name: &'static str,
    target: usize,
    expected_entry: &[u8],
    rip_rel_disp_offsets: &[usize],
    hook_fn: usize,
    out_orig: &AtomicUsize,
) -> Result<PreparedDetour, String> {
    if expected_entry.len() < 5 {
        return Err(format!("{name}: entry slice < 5 bytes"));
    }
    let actual = unsafe { std::slice::from_raw_parts(target as *const u8, expected_entry.len()) };
    if actual != expected_entry {
        return Err(format!(
            "{name} @ {target:#x}: prologue mismatch (expected {:02x?}, got {:02x?})",
            expected_entry, actual
        ));
    }

    let relay = arena.alloc(14)?;
    let rel = (relay as isize) - ((target + 5) as isize);
    let rel32 = i32::try_from(rel)
        .map_err(|_| format!("{name}: relay distance {rel:#x} overflows i32"))?;
    write_abs_jmp(relay as *mut u8, hook_fn);

    let tramp = arena.alloc(expected_entry.len() + 14)?;
    let mut prologue = expected_entry.to_vec();
    for &disp_off in rip_rel_disp_offsets {
        if disp_off + 4 > prologue.len() {
            return Err(format!("{name}: invalid rip_rel offset {disp_off}"));
        }
        let old_disp = i32::from_le_bytes(prologue[disp_off..disp_off + 4].try_into().unwrap()) as isize;
        let orig_next_ip = (target + disp_off + 4) as isize;
        let abs_dest = orig_next_ip.wrapping_add(old_disp);
        let new_next_ip = (tramp + disp_off + 4) as isize;
        let new_disp = i32::try_from(abs_dest - new_next_ip)
            .map_err(|_| format!("{name}: RIP-relative target {abs_dest:#x} too far from tramp {tramp:#x}"))?;
        prologue[disp_off..disp_off + 4].copy_from_slice(&new_disp.to_le_bytes());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(prologue.as_ptr(), tramp as *mut u8, prologue.len());
    }
    write_abs_jmp((tramp + prologue.len()) as *mut u8, target + prologue.len());

    out_orig.store(tramp, Ordering::Release);

    let mut patch_bytes = vec![0x90u8; expected_entry.len()];
    patch_bytes[0] = 0xE9;
    patch_bytes[1..5].copy_from_slice(&rel32.to_le_bytes());

    Ok(PreparedDetour { name, target, patch_bytes })
}

/// Verifies `addr` matches `expected` (when `Some`) and writes `replacement` with `VirtualProtect`.
pub unsafe fn patch_bytes(addr: usize, expected: Option<&[u8]>, replacement: &[u8]) -> Result<(), String> {
    if let Some(exp) = expected {
        let actual = unsafe { std::slice::from_raw_parts(addr as *const u8, exp.len()) };
        if actual != exp {
            return Err(format!(
                "patch @ {addr:#x}: bytes mismatch (expected {:02x?}, got {:02x?})",
                exp, actual
            ));
        }
    }
    let mut old = 0u32;
    let ok = unsafe {
        VirtualProtect(
            addr as *const c_void,
            replacement.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        )
    };
    if ok == 0 {
        return Err(format!("VirtualProtect(RWX) failed at {addr:#x}"));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(replacement.as_ptr(), addr as *mut u8, replacement.len());
        let mut dummy = 0u32;
        VirtualProtect(addr as *const c_void, replacement.len(), old, &mut dummy);
        FlushInstructionCache(GetCurrentProcess(), addr as *const c_void, replacement.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::arch::naked_asm;

    #[unsafe(naked)]
    extern "system" fn dummy_add_ten(x: i32) -> i32 {
        naked_asm!(
            "push rsi",
            "sub rsp, 0x20",
            "lea eax, [rcx + 10]",
            "add rsp, 0x20",
            "pop rsi",
            "ret",
        )
    }

    static ORIG_DUMMY: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn hooked_add_ten(x: i32) -> i32 {
        let orig: extern "system" fn(i32) -> i32 =
            unsafe { std::mem::transmute(ORIG_DUMMY.load(Ordering::Acquire)) };
        orig(x) + 100
    }

    #[test]
    fn nearby_detour_roundtrip_works() {
        let target = dummy_add_ten as *const () as usize;
        assert_eq!(dummy_add_ten(7), 17);

        let mut arena = TrampolineArena::near(target).expect("allocate nearby arena");
        let prep = unsafe {
            prepare_detour(
                &mut arena,
                "dummy_add_ten",
                target,
                &[0x56, 0x48, 0x83, 0xEC, 0x20],
                &[],
                hooked_add_ten as *const () as usize,
                &ORIG_DUMMY,
            )
            .expect("prepare detour")
        };
        arena.seal_executable().expect("seal RX");
        unsafe {
            patch_bytes(prep.target, None, &prep.patch_bytes).expect("apply jump");
        }

        assert_eq!(dummy_add_ten(7), 117);
    }

    static RIP_VALUE: AtomicUsize = AtomicUsize::new(0x1234_5678);
    static ORIG_RIP_FN: AtomicUsize = AtomicUsize::new(0);

    #[unsafe(naked)]
    extern "system" fn dummy_read_rip() -> usize {
        naked_asm!(
            "mov rax, qword ptr [rip + {val}]",
            "ret",
            val = sym RIP_VALUE,
        )
    }

    extern "system" fn hooked_read_rip() -> usize {
        let orig: extern "system" fn() -> usize =
            unsafe { std::mem::transmute(ORIG_RIP_FN.load(Ordering::Acquire)) };
        orig() + 1
    }

    #[test]
    fn nearby_detour_relocates_rip_relative_disp32() {
        let target = dummy_read_rip as *const () as usize;
        assert_eq!(dummy_read_rip(), 0x1234_5678);

        let orig_bytes = unsafe { std::slice::from_raw_parts(target as *const u8, 7).to_vec() };
        assert_eq!(&orig_bytes[..3], &[0x48, 0x8B, 0x05]);

        let mut arena = TrampolineArena::near(target).expect("allocate nearby arena");
        let prep = unsafe {
            prepare_detour(
                &mut arena,
                "dummy_read_rip",
                target,
                &orig_bytes,
                &[3],
                hooked_read_rip as *const () as usize,
                &ORIG_RIP_FN,
            )
            .expect("prepare rip detour")
        };
        arena.seal_executable().expect("seal RX");
        unsafe {
            patch_bytes(prep.target, None, &prep.patch_bytes).expect("apply jump");
        }

        assert_eq!(dummy_read_rip(), 0x1234_5679);
    }
}
