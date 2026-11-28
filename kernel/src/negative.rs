//! Kernel-hardening negative tests (`qtest-negative`).
//!
//! Every check here **must fault**. The point is not that the operation is
//! rejected by a software check, but that the CPU's SMEP, SMAP, NX, write
//! protect, and user/supervisor page bits stop it at the instruction.
//!
//! Data-fault probes use an `.ex_table` entry: the faulting load/store is in
//! kernel text, so the normal fixup lookup redirects it to a small handler that
//! returns `1`. Instruction-fetch faults are different: the saved `RIP` is the
//! target address (a user page or the heap), so [`handle_page_fault`] recognises
//! the armed probe and resumes at [`exec_fault_fixup`] with the original return
//! address still on the stack.
//!
//! The two ring-3 checks build a tiny ELF in memory, spawn it, wait for the
//! process to become a zombie, and require exit status `-SIGSEGV`. A kernel
//! page fault from CPL 3 must terminate the process, never panic the kernel.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_log::{info, warn};
use centaur_mm::paging::Permissions;
use centaur_mm::{VirtAddr, PAGE_SIZE};

use crate::{mm, process, sched};

/// Address of the instruction-fetch probe that is currently armed, or zero.
static EXEC_PROBE: AtomicU64 = AtomicU64::new(0);

/// A byte that the linker places in `.rodata`; the write probe targets it.
#[used]
#[link_section = ".rodata.negative"]
static RODATA_PROBE: u8 = 0xA5;

// Register/stack contract:
//   RDI = address to call. Returns EAX = 0 when the call returned normally, and
//   EAX = 1 when the instruction fetch faulted (the trap hook resumes at
//   `exec_fault_fixup`, with the CALL return address still on the stack).
#[unsafe(naked)]
unsafe extern "C" fn probe_call(_target: u64) -> u32 {
    core::arch::naked_asm!("call rdi", "ret")
}

// Register/stack contract: entered by the trap hook with RSP pointing at the
// return address pushed by `probe_call`. Returns EAX = 1.
#[unsafe(naked)]
unsafe extern "C" fn exec_fault_fixup() -> u32 {
    core::arch::naked_asm!("mov eax, 1", "ret")
}

// Register/stack contract:
//   RDI = byte address. Writes one byte; returns EAX = 0 on success and EAX = 1
//   when the write faulted. The `.ex_table` entry redirects the store.
#[unsafe(naked)]
unsafe extern "C" fn probe_write(_address: *mut u8) -> u32 {
    core::arch::naked_asm!(
        "1: mov byte ptr [rdi], 1",
        "xor eax, eax",
        "ret",
        "2: mov eax, 1",
        "ret",
        ".pushsection .ex_table,\"a\",@progbits",
        ".balign 8",
        ".quad 1b, 2b",
        ".popsection",
    );
}

// Register/stack contract:
//   RDI = byte address. Reads one byte; returns EAX = 0 on success and EAX = 1
//   when the read faulted. The `.ex_table` entry redirects the load.
#[unsafe(naked)]
unsafe extern "C" fn probe_read(_address: *const u8) -> u32 {
    core::arch::naked_asm!(
        "1: mov al, byte ptr [rdi]",
        "xor eax, eax",
        "ret",
        "2: mov eax, 1",
        "ret",
        ".pushsection .ex_table,\"a\",@progbits",
        ".balign 8",
        ".quad 1b, 2b",
        ".popsection",
    );
}

/// Recognise an armed instruction-fetch probe and resume past it.
///
/// Called by the page-fault handler for supervisor-mode faults whose faulting
/// `RIP` is not in the exception table.
pub fn handle_page_fault(frame: &mut centaur_cpu::TrapFrame) -> bool {
    let armed = EXEC_PROBE.load(Ordering::Acquire);
    if armed != 0 && frame.rip == armed && frame.error & 1 != 0 {
        EXEC_PROBE.store(0, Ordering::Release);
        frame.rip = exec_fault_fixup as *const () as u64;
        return true;
    }
    false
}

/// Run every negative test. Returns `true` when each one faulted.
pub fn run() -> bool {
    info!(target: "negative", "starting kernel-hardening negative tests");
    let features = crate::features::features();
    if !features.smep || !features.smap {
        warn!(
            target: "negative",
            "SMEP={} SMAP={}; run this gate with `-cpu max`",
            features.smep,
            features.smap
        );
        return false;
    }

    let mut passed = true;
    passed &= check_write_rodata();
    passed &= check_smap_read();
    passed &= check_smep_execute();
    passed &= check_heap_execute();
    passed &= check_user_kernel_read();
    passed &= check_user_stack_guard();
    if passed {
        crate::kprintln!("QTEST: negative ok");
    } else {
        crate::kprintln!("QTEST: negative FAILED");
    }
    passed
}

fn check_write_rodata() -> bool {
    // SAFETY: the symbol is a static in the read-only data section; taking its
    // address is always valid.
    let address = unsafe { core::ptr::addr_of!(RODATA_PROBE) as *const u8 as *mut u8 };
    // The probe must be in mapped read-only memory.
    if address.is_null() {
        return false;
    }
    // SAFETY: the probe only dereferences the supplied kernel address, and the
    // fault is redirected by the exception table.
    let faulted = unsafe { probe_write(address) } == 1;
    if faulted {
        crate::kprintln!("QTEST: negative rodata write fault");
    } else {
        warn!(target: "negative", "write to rodata did not fault");
    }
    faulted
}

fn check_smap_read() -> bool {
    let Some(mut space) = mm::address_space::AddressSpace::new_user() else {
        return false;
    };
    let Some(frame) = mm::frame::alloc_frame() else {
        return false;
    };
    let Some(physical) = mm::frame::phys_to_virt(frame) else {
        let _ = mm::frame::free_frame(frame);
        return false;
    };
    // SAFETY: the frame is exclusively owned and mapped through the direct map.
    unsafe {
        core::ptr::write_volatile(physical.get() as *mut u8, 0x5A);
    }
    let address = 0x0060_0000u64;
    let Some(virtual_address) = VirtAddr::try_new(address) else {
        return false;
    };
    if space
        .map_phys(
            virtual_address,
            frame,
            PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .is_err()
    {
        return false;
    }
    if !mm::address_space::install(space) {
        return false;
    }
    // SAFETY: `address` is a mapped user page and the fault is redirected by
    // the exception table; no `stac` is executed.
    let faulted = unsafe { probe_read(address as *const u8) } == 1;
    mm::address_space::uninstall();
    if faulted {
        crate::kprintln!("QTEST: negative smap read fault");
    } else {
        warn!(target: "negative", "supervisor read of a user page did not fault");
    }
    faulted
}

fn check_smep_execute() -> bool {
    let Some(mut space) = mm::address_space::AddressSpace::new_user() else {
        return false;
    };
    let Some(frame) = mm::frame::alloc_frame() else {
        return false;
    };
    let Some(physical) = mm::frame::phys_to_virt(frame) else {
        let _ = mm::frame::free_frame(frame);
        return false;
    };
    // A single `ret`: if SMEP is off, the call returns normally.
    // SAFETY: the frame is exclusively owned and mapped through the direct map.
    unsafe {
        core::ptr::write_volatile(physical.get() as *mut u8, 0xB8);
        core::ptr::write_volatile((physical.get() as *mut u8).add(1), 0x34);
        core::ptr::write_volatile((physical.get() as *mut u8).add(2), 0x12);
        core::ptr::write_volatile((physical.get() as *mut u8).add(3), 0x00);
        core::ptr::write_volatile((physical.get() as *mut u8).add(4), 0x00);
        core::ptr::write_volatile((physical.get() as *mut u8).add(5), 0xC3);
    }
    let address = 0x1234_5000u64;
    let Some(virtual_address) = VirtAddr::try_new(address) else {
        return false;
    };
    if space
        .map_phys(
            virtual_address,
            frame,
            PAGE_SIZE,
            Permissions::user_read_execute(),
        )
        .is_err()
    {
        return false;
    }
    if !mm::address_space::install(space) {
        return false;
    }
    EXEC_PROBE.store(address, Ordering::Release);
    // SAFETY: `address` is a mapped user page. A fetch fault is caught by the
    // armed probe hook, not by dereferencing memory in Rust.
    let faulted = unsafe { probe_call(address) } == 1;
    EXEC_PROBE.store(0, Ordering::Release);
    mm::address_space::uninstall();
    if faulted {
        crate::kprintln!("QTEST: negative smep execute fault");
    } else {
        warn!(target: "negative", "supervisor execution of a user page did not fault");
    }
    faulted
}

fn check_heap_execute() -> bool {
    let layout = core::alloc::Layout::from_size_align(PAGE_SIZE as usize, PAGE_SIZE as usize);
    let Ok(layout) = layout else {
        return false;
    };
    // SAFETY: the layout has a nonzero size and the returned allocation is
    // owned by this test until it is deallocated below.
    let pointer = unsafe { alloc::alloc::alloc(layout) };
    if pointer.is_null() {
        return false;
    }
    // A single `ret`: if the heap page were executable, the call returns.
    // SAFETY: `pointer` names a live writable allocation of `PAGE_SIZE` bytes.
    unsafe {
        core::ptr::write_bytes(pointer, 0, PAGE_SIZE as usize);
        core::ptr::write_volatile(pointer, 0xB8);
        core::ptr::write_volatile(pointer.add(1), 0x34);
        core::ptr::write_volatile(pointer.add(2), 0x12);
        core::ptr::write_volatile(pointer.add(3), 0x00);
        core::ptr::write_volatile(pointer.add(4), 0x00);
        core::ptr::write_volatile(pointer.add(5), 0xC3);
    }
    let address = pointer as u64;
    EXEC_PROBE.store(address, Ordering::Release);
    // SAFETY: the address points into a live kernel heap allocation. A fetch
    // fault is caught by the armed probe hook.
    let faulted = unsafe { probe_call(address) } == 1;
    EXEC_PROBE.store(0, Ordering::Release);
    // SAFETY: the allocation came from the same layout and is no longer used.
    unsafe { alloc::alloc::dealloc(pointer, layout) };
    if faulted {
        crate::kprintln!("QTEST: negative heap execute fault");
    } else {
        warn!(target: "negative", "execution from the heap did not fault");
    }
    faulted
}

fn check_user_kernel_read() -> bool {
    // `mov rax, 0xfffffffffffff000; mov rax, [rax]` then exit(77) if it did not
    // fault. The kernel half is supervisor-only, so the load raises #PF with
    // the user bit set and the process is killed.
    const CODE: &[u8] = &[
        0x48, 0xB8, 0x00, 0xF0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // mov rax, imm64
        0x48, 0x8B, 0x00, // mov rax, [rax]
        0xBF, 0x4D, 0x00, 0x00, 0x00, // mov edi, 77
        0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, syscall::Exit
        0x0F, 0x05, // syscall
        0xEB, 0xFE, // jmp $
    ];
    let status = run_user_code(CODE, "neg-kernel-read");
    let faulted = status == Some(-process::SIGSEGV);
    if faulted {
        crate::kprintln!("QTEST: negative user kernel access fault");
    } else {
        warn!(target: "negative", "user read of a kernel address: status {:?}", status);
    }
    faulted
}

fn check_user_stack_guard() -> bool {
    // Walk down the stack one page at a time. The stack VMA ends at a guard
    // page that is deliberately left unmapped, so this faults there.
    const CODE: &[u8] = &[
        0x48, 0x81, 0xEC, 0x00, 0x10, 0x00, 0x00, // sub rsp, 0x1000
        0x48, 0x89, 0x04, 0x24, // mov [rsp], rax
        0xEB, 0xF3, // jmp back to the subtraction
    ];
    let status = run_user_code(CODE, "neg-stack-guard");
    let faulted = status == Some(-process::SIGSEGV);
    if faulted {
        crate::kprintln!("QTEST: negative user stack guard fault");
    } else {
        warn!(target: "negative", "user stack overflow: status {:?}", status);
    }
    faulted
}

/// Spawn a tiny ELF, drive it until it exits, and return its status.
fn run_user_code(code: &[u8], name: &str) -> Option<i32> {
    let elf = elf_with_code(code);
    let pid = process::spawn_from_elf(&elf, name, &[])?;
    // Yield rather than sleep: the probe exits from a trap context, and
    // relying on a timer wake here made the test sensitive to a scheduler
    // race. A cooperative yield directly gives the new thread its turn.
    let mut spins = 0u32;
    while !process::is_zombie(pid) {
        if spins >= 1_000_000 {
            warn!(target: "negative", "user probe {name} did not exit");
            return None;
        }
        spins = spins.saturating_add(1);
        sched::yield_now();
    }
    process::exit_status_of(pid)
}

/// Build a one-segment ELF64 image whose entry executes `code`.
fn elf_with_code(code: &[u8]) -> Vec<u8> {
    const CODE_OFFSET: usize = 0x1000;
    const VADDR: u64 = 0x40_0000;
    let mut bytes = vec![0u8; CODE_OFFSET + code.len()];
    bytes[0..4].copy_from_slice(&centaur_elf::ELF_MAGIC);
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // ELFDATA2LSB
    bytes[6] = 1; // EV_CURRENT
    bytes[16] = 2; // ET_EXEC
    bytes[18] = 62; // EM_X86_64
    bytes[20] = 1;
    bytes[24..32].copy_from_slice(&VADDR.to_le_bytes()); // e_entry
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    let ph = 64;
    bytes[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    bytes[ph + 4..ph + 8].copy_from_slice(&(centaur_elf::PF_R | centaur_elf::PF_X).to_le_bytes());
    bytes[ph + 8..ph + 16].copy_from_slice(&(CODE_OFFSET as u64).to_le_bytes()); // p_offset
    bytes[ph + 16..ph + 24].copy_from_slice(&VADDR.to_le_bytes()); // p_vaddr
    bytes[ph + 32..ph + 40].copy_from_slice(&(code.len() as u64).to_le_bytes()); // p_filesz
    bytes[ph + 40..ph + 48].copy_from_slice(&(code.len() as u64).to_le_bytes()); // p_memsz
    bytes[ph + 48..ph + 56].copy_from_slice(&4096u64.to_le_bytes()); // p_align
    bytes[CODE_OFFSET..].copy_from_slice(code);
    bytes
}
