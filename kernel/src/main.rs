#![deny(missing_docs)]
//! Chiron kernel entry point and early boot.
//!
//! [`_start`] records the stack bounds and hands off to [`kmain`], which
//! initialises COM1, validates and attaches Limine's framebuffer, installs the
//! console and logger, prints the boot banner and memory map, builds the
//! physical frame allocator, and constructs the kernel's own page tables.
//!
//! `kmain` then switches `CR3` and `RSP` to the new address space and never
//! returns. [`kmain_after_switch`] continues on the new stack: it verifies the
//! switch, rebuilds the framebuffer on its write-combining mapping, installs the
//! GDT/IDT with guarded IST stacks, parses ACPI, brings up the APIC/timer, runs
//! the memory self-tests, and reclaims bootloader memory.
//!
//! With `qtest-*` features the kernel deliberately triggers one fault at the end
//! so `cargo xtask qtest` can verify the corresponding handler.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

#[macro_use]
mod bootmark;
mod acpi;
mod ahci;
mod apic;
mod bench;
mod block;
mod bootopts;
mod cap;
mod channel;
mod console;
mod cpu;
mod crash;
mod dma;
mod early_idt;
mod extable;
mod fb;
mod features;
mod fpu;
mod fs;
mod futex;
mod gdt;
mod hoofprint;
mod hwinfo;
mod idt;
mod input;
mod kobject;
mod limits;
// The checker's entry points are used by different feature combinations
// (`lockdep` alone builds the table; `qtest-lockdep` exercises it).
#[cfg(feature = "lockdep")]
#[allow(dead_code)]
mod lockdep;
mod log;
mod logring;
mod mm;
mod mmio;
// The receive path is exercised by the MG 11.2 service thread and the
// `qtest-net-*` builds; the default boot only calls `net::init`.
#[cfg(feature = "qtest-negative")]
mod negative;
#[allow(dead_code)]
mod net;
mod nvme;
mod opwait;
mod panic;
mod pci;
mod percpu;
#[cfg(feature = "selftest")]
mod phase4;
mod pipe;
mod power;
mod process;
#[cfg(feature = "qtest-r4")]
mod r4test;
mod rand;
mod ring;
mod rtc;
mod sched;
mod serial;
mod signal;
mod smp;
mod socket;
mod spawn;
mod splash;
mod stackprot;
#[cfg(any(feature = "qtest-stress", feature = "qtest-soak"))]
mod stress;
mod sync;
mod syscall;
mod thread;
mod time;
mod timer;
mod trap;
mod virtio;
mod virtio_blk;
// See the note on `net`: transmit is wired in MG 11.2.
#[allow(dead_code)]
mod virtio_net;
mod vmo;
mod wait_many;
mod xhci;

use core::fmt::Write;

use centaur_log::{info, warn};
use limine::request::MemmapResponse;
use limine::request::{
    ExecutableAddressRequest, ExecutableCmdlineRequest, FramebufferRequest, HhdmRequest,
    MemmapRequest, ModulesRequest, MpRequest, RsdpRequest,
};
use limine::{BaseRevision, RequestsEndMarker, RequestsStartMarker};

use crate::console::Console;
use crate::fb::FbConsole;
use crate::mm::paging::FramebufferMap;
use crate::serial::SerialPort;

/// Limine requests start marker; the bootloader ignores requests before it.
#[used]
#[link_section = ".requests_start"]
static REQUESTS_START: RequestsStartMarker = RequestsStartMarker::new();

/// Request a specific Limine base revision (currently the highest supported).
#[used]
#[link_section = ".requests"]
static BASE_REVISION: BaseRevision = BaseRevision::new();

/// Request a framebuffer.
#[used]
#[link_section = ".requests"]
static FRAMEBUFFER: FramebufferRequest = FramebufferRequest::new();

/// Request the memory map.
#[used]
#[link_section = ".requests"]
static MEMORY_MAP: MemmapRequest = MemmapRequest::new();

/// Request the higher-half direct map offset.
#[used]
#[link_section = ".requests"]
static HHDM: HhdmRequest = HhdmRequest::new();

/// Request the RSDP (ACPI root) address.
#[used]
#[link_section = ".requests"]
static RSDP: RsdpRequest = RsdpRequest::new();

/// Request the executable's physical and virtual base addresses.
#[used]
#[link_section = ".requests"]
static EXECUTABLE_ADDRESS: ExecutableAddressRequest = ExecutableAddressRequest::new();

/// Request the list of loaded boot modules.
#[used]
#[link_section = ".requests"]
static MODULES: ModulesRequest = ModulesRequest::new();

/// Request the kernel command line.
#[used]
#[link_section = ".requests"]
static CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();

/// Request the firmware CPU list and ask Limine to enable x2APIC when the CPU
/// supports it. The APs stay parked until [`smp::init`] releases them.
#[used]
#[link_section = ".requests"]
static SMP: MpRequest = MpRequest::new(0);

/// Limine requests end marker; the bootloader ignores requests after it.
#[used]
#[link_section = ".requests_end"]
static REQUESTS_END: RequestsEndMarker = RequestsEndMarker::new();

/// The kernel entry point, called by Limine.
///
/// Limine drops us here in 64-bit long mode with paging and a stack already
/// set up; there is no C runtime, so we cannot unwind or return.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    // Make any early exception visible instead of a silent triple fault. This
    // must be the first Rust statement and uses only Limine's ring-0 selector.
    early_idt::init();
    bootstep!(0, "_start");
    // Install a canary before the first protected frame is created. The CSPRNG
    // does not exist yet; `init_early` uses the TSC and is reseeded later.
    stackprot::init_early();
    cpu::init_stack_bounds();
    kmain();
}

/// Early boot on Limine's stack and page tables.
fn kmain() -> ! {
    let mut serial = SerialPort::com1();
    serial.init();
    let _ = writeln!(serial, "CentaurOS / Chiron kernel booting (early serial)");

    if !BASE_REVISION.is_supported() {
        let _ = writeln!(serial, "warning: unsupported Limine base revision");
    }

    let framebuffer = attach_framebuffer(&mut serial, None);
    let mut boot_console = Console::new(serial);
    boot_console.set_fb(framebuffer);
    console::init(boot_console);
    log::init();

    // Boot options and Hoofprint come before the splash so `splash=`, `quiet`,
    // and `trace` are already in effect when the first frame is painted.
    let early_cmdline = CMDLINE
        .response()
        .map(|response| response.cmdline())
        .unwrap_or("");
    bootopts::init(early_cmdline);
    if hoofprint::init(early_cmdline) {
        info!(target: "hoofprint", "tracing enabled from the kernel command line");
    }
    splash::init();

    info!(target: "boot", "CentaurOS / Chiron kernel booting");
    if !BASE_REVISION.is_supported() {
        warn!(target: "boot", "unsupported Limine base revision");
    }

    // Test-only: Limine has already applied the KASLR slide, so the executable
    // virtual base is the randomized kernel base. Exit immediately so `xtask`
    // can boot the same image twice and compare.
    #[cfg(feature = "qtest-kaslr")]
    {
        let base = EXECUTABLE_ADDRESS
            .response()
            .map_or(0, |response| response.virtual_base);
        crate::kqtest!("QTEST: kaslr base={:#x}", base);
        cpu::isa_debug_exit(cpu::QTEST_KASLR);
        cpu::halt_loop();
    }

    if let Some((width, height, cols, rows)) = console::with(|c| c.fb_geometry()).flatten() {
        info!(
            target: "fb",
            "framebuffer {}x{} text {}x{}",
            width,
            height,
            cols,
            rows
        );
    }

    let hhdm = HHDM.response().map_or(0, |resp| resp.offset);
    if hhdm != 0 {
        info!(target: "mm", "HHDM offset: {:#x}", hhdm);
    }

    if let Some(resp) = MEMORY_MAP.response() {
        for entry in resp.entries() {
            info!(
                target: "mm",
                "memmap: {:#x}-{:#x} type={} ({})",
                entry.base,
                entry.base + entry.length,
                entry.type_,
                memmap_type(entry.type_),
            );
        }
    }

    // The frame allocator must exist before any page table can be built. Its
    // accounting is also the input to the page-table map extent.
    match MEMORY_MAP.response() {
        Some(response) => match mm::frame::init(response, hhdm) {
            Ok(stats) => {
                let _ = stats;
                crate::kqtest!(
                    "QTEST: memory ok usable_frames={} usable_mib={}",
                    stats.usable_frames,
                    mm::frame::frames_to_mib(stats.usable_frames),
                );
                #[cfg(feature = "selftest")]
                if !mm::frame::self_test() {
                    warn!(target: "mm", "frame allocator self-test failed");
                }
                mm::frame::reserve_low_frame();
            }
            Err(error) => warn!(target: "mm", "frame allocator init failed: {:?}", error),
        },
        None => warn!(target: "mm", "bootloader did not provide a memory map"),
    }
    splash::step(1, splash::MILESTONES);

    // CPU protection features must be on before the new page tables use NX and
    // before the framebuffer alias is replaced.
    let _ = features::init();
    bootstep!(1, "cpu-features");
    #[cfg(feature = "checkpoints")]
    {
        let (physical, virtual_base) = EXECUTABLE_ADDRESS.response().map_or((0, 0), |response| {
            (response.physical_base, response.virtual_base)
        });
        bootmark::put_str("BOOTSTEP exec-base virt=");
        bootmark::put_hex(virtual_base);
        bootmark::put_str(" phys=");
        bootmark::put_hex(physical);
        bootmark::put_str("\r\n");
    }

    bootstep!(2, "paging-build-before");
    let Some(mapping) = build_page_tables(hhdm) else {
        panic!("cannot build the kernel page tables");
    };
    crate::kqtest!(
        "QTEST: page tables built root={:#x} stack={:#x}",
        mapping.root.get(),
        mapping.stack_top
    );
    bootstep!(3, "paging-build-after");

    // This never returns to Limine's stack or page tables.
    bootstep!(4, "cr3-switch-before");
    crate::mm::paging::activate(mapping, kmain_after_switch);
}

/// Continue boot on the kernel's own stack and page tables.
extern "C" fn kmain_after_switch() -> ! {
    bootstep!(5, "cr3-switch-after");
    #[cfg(feature = "qtest-pat")]
    {
        let value = crate::mm::paging::pat_value();
        if value == crate::mm::paging::PAT_EXPECTED {
            crate::kqtest!("QTEST: pat ok value={:#x}", value);
            cpu::isa_debug_exit(cpu::QTEST_PAT);
        } else {
            crate::kqtest!("QTEST: pat mismatch value={:#x}", value);
            cpu::isa_debug_exit(cpu::QTEST_PANIC);
        }
        cpu::halt_loop();
    }
    cpu::init_stack_bounds();
    if !crate::mm::paging::verify_switch() {
        panic!("CR3 switch verification failed");
    }

    // The early console rendered through Limine's HHDM alias. Rebuild it on the
    // write-combining window now that our tables are active, then point the
    // splash at the same window.
    rebuild_framebuffer();
    splash::rebase(crate::mm::paging::framebuffer_base() as usize);

    #[cfg(feature = "selftest")]
    if !crate::mm::paging::self_test() {
        warn!(target: "paging", "page-table API self-test failed");
    }
    #[cfg(feature = "selftest")]
    if mmio::self_test() {
        crate::kqtest!("QTEST: ioremap ok");
    } else {
        warn!(target: "mmio", "guarded MMIO mapping self-test failed");
    }

    // Exercise the RX path without blocking: if a byte was typed into the
    // serial console during boot, report it. qtest sends no input, so this is
    // normally silent.
    if let Some(byte) = console::with(|c| c.serial_mut().try_read_byte()).flatten() {
        info!(target: "serial", "RX: {:#04x}", byte);
    }

    // The GDT/TSS need the guarded stacks allocated by the page-table builder.
    gdt::init(percpu::BOOT_CPU, crate::mm::stack::boot_top());
    idt::init(percpu::BOOT_CPU);
    info!(
        target: "cpu",
        "GDT, TSS, and IDT loaded with guarded IST stacks ({} fixup entries)",
        extable::len()
    );

    if !syscall::init() {
        warn!(target: "syscall", "SYSCALL/SYSRET MSRs did not program correctly");
    }

    // ACPI tables are reached through the HHDM, which is now our mapping.
    let hhdm = crate::mm::frame::hhdm().map_or(0, |hhdm| hhdm.offset());
    let acpi = match RSDP.response() {
        Some(response) => acpi::init(response.address as u64, hhdm),
        None => {
            warn!(target: "acpi", "bootloader did not provide an RSDP");
            None
        }
    };

    let mut timer_ready = false;
    if let Some(acpi) = &acpi {
        if apic::init(acpi) {
            timer_ready = timer::init(acpi);
        } else {
            warn!(target: "apic", "APIC bring-up failed; timer stays off");
        }
    } else {
        warn!(target: "boot", "no ACPI tables; APIC and timer are unavailable");
    }

    let cpu_features = features::features();
    rand::init(&cpu_features);
    bootstep!(20, "stackprot-reseed-before");
    stackprot::reseed();
    bootstep!(21, "stackprot-reseed-after");
    #[cfg(feature = "selftest")]
    if stackprot::self_test() {
        crate::kqtest!("QTEST: stack canary ok");
    } else {
        warn!(target: "stackprot", "stack canary was not seeded");
    }
    bootstep!(22, "rand-selftest-before");
    #[cfg(feature = "selftest")]
    if rand::self_test() {
        crate::kqtest!("QTEST: rng ok");
    } else {
        warn!(target: "rng", "CSPRNG self-test failed");
    }
    bootstep!(23, "rand-selftest-after");

    bootstep!(24, "trap-selftest-before");
    #[cfg(feature = "selftest")]
    if !trap::self_test() {
        panic!("trap self-test failed");
    }
    bootstep!(25, "trap-selftest-after");

    if timer_ready {
        bootstep!(18, "sti-before");
        cpu::enable_interrupts();
        bootstep!(19, "sti-after");
    }
    #[cfg(feature = "selftest")]
    if timer_ready {
        let result = timer::self_test();
        info!(
            target: "time",
            "self-test: ticks={} delta={} start={} end={} monotonic={}",
            timer::ticks(),
            result.tick_delta,
            result.start_ns,
            result.end_ns,
            result.monotonic,
        );
        if result.passed() {
            crate::kqtest!("QTEST: ticks ok delta={}", result.tick_delta);
            crate::kqtest!(
                "QTEST: monotonic ok start={} end={}",
                result.start_ns,
                result.end_ns
            );
        } else {
            warn!(target: "time", "timer self-test failed: {:?}", result);
        }
    }
    splash::step(2, splash::MILESTONES);

    #[cfg(feature = "selftest")]
    if !crate::mm::stack::self_test() {
        warn!(target: "stack", "guarded stack self-test failed");
    }

    // The heap needs the frame allocator and the live page tables, and it must
    // exist before any `alloc` type (including the VMA tree) is constructed.
    if !mm::heap::init() {
        panic!("kernel heap initialisation failed");
    }
    #[cfg(feature = "selftest")]
    if !mm::heap::self_test() {
        warn!(target: "heap", "heap smoke test failed");
    }

    // Threads need the heap (names/boxes), guarded stacks, and the TSS. The
    // scheduler installs the per-CPU record in IA32_GS_BASE and creates the
    // idle thread; the running boot context becomes thread 0.
    if !sched::init() {
        panic!("scheduler initialisation failed");
    }
    crate::kqtest!("QTEST: scheduler ready threads={}", sched::thread_count());

    // Release the application processors now that the heap, scheduler, and
    // per-CPU infrastructure exist. APs run from the bootloader stack until
    // they switch to their idle stack, so the bootloader's memory must stay
    // reserved until every CPU is online.
    let topology = match SMP.response() {
        Some(response) => smp::init(response),
        None => {
            warn!(target: "smp", "bootloader did not provide an MP response");
            smp::Topology {
                present: 1,
                online: 1,
            }
        }
    };
    if topology.online < topology.present {
        warn!(
            target: "smp",
            "continuing with {} of {} CPUs",
            topology.online,
            topology.present
        );
    }

    // Every CPU now uses the kernel's page tables and its own stack, so the
    // abandoned Limine root and the reclaimable bootloader regions are dead.
    // Everything Limine provided has been consumed: the memory map is in the
    // frame allocator, the framebuffer is on our window, the RSDP/ACPI data has
    // been copied.
    let _ = mm::paging::release_boot_tables();
    let released = mm::frame::reclaim_bootloader();
    let stats = mm::frame::stats();
    info!(
        target: "mm",
        "post-reclaim: usable {} MiB free {} MiB allocated {} MiB ({} frames released)",
        mm::frame::frames_to_mib(stats.usable_frames),
        mm::frame::frames_to_mib(stats.free_frames),
        mm::frame::frames_to_mib(stats.allocated_frames),
        released,
    );

    #[allow(unused_mut, unused_assignments, unused_variables)]
    let mut init_started = false;
    #[allow(unused_mut, unused_assignments, unused_variables)]
    let mut disk_root = false;
    #[cfg(not(any(
        feature = "qtest-panic",
        feature = "qtest-double-fault",
        feature = "qtest-stack-overflow",
        feature = "qtest-ro-page",
        feature = "qtest-lockdep",
        feature = "qtest-net-arp",
        feature = "qtest-net-stack",
        feature = "qtest-net-tcp",
        feature = "qtest-negative",
        feature = "qtest-bench"
    )))]
    {
        let fadt = acpi.as_ref().and_then(|acpi| acpi.fadt.as_ref());
        let sleep_types = acpi.as_ref().and_then(|acpi| acpi.s5);
        power::init(fadt, sleep_types);
        if let Some(acpi) = &acpi {
            if pci::init(acpi) {
                #[cfg(feature = "selftest")]
                if !pci::self_test() {
                    warn!(target: "pci", "PCI self-test failed");
                }
            }
        }
        if !rtc::init(fadt) {
            warn!(target: "rtc", "no stable wall clock at boot");
        }
        if input::init() {
            #[cfg(feature = "selftest")]
            if !input::self_test() {
                warn!(target: "input", "input self-test failed");
            }
        }
        pci::register_driver(virtio_blk::driver());
        pci::register_driver(nvme::driver());
        pci::register_driver(ahci::driver());
        pci::register_driver(xhci::driver());
        pci::register_driver(virtio_net::driver());
        let attached = pci::probe_drivers();
        info!(target: "driver", "{} PCI driver(s) attached", attached);
        net::bring_up();
        let _ = block::init();
        #[cfg(feature = "selftest")]
        let _ = hwinfo::self_test();
        splash::step(3, splash::MILESTONES);

        let cmdline = CMDLINE
            .response()
            .map(|response| response.cmdline())
            .unwrap_or("");
        if let Some(device_name) = cmdline_value(cmdline, "root") {
            match block::by_name(device_name) {
                Some(device) => {
                    disk_root = fs::init_from_cfs(device);
                    if !disk_root {
                        warn!(target: "cfs", "root={} mount failed; falling back to initramfs", device_name);
                    }
                }
                None => warn!(target: "cfs", "unknown root device '{}'", device_name),
            }
            // A benchmark image can be attached over NVMe while the generic
            // boot configuration still says `root=virtio`. Try the other
            // supported driver rather than silently falling back to tmpfs.
            if !disk_root && matches!(device_name, "virtio" | "virtio-blk" | "disk") {
                if let Some(device) = block::by_name("nvme") {
                    disk_root = fs::init_from_cfs(device);
                    if disk_root {
                        crate::kqtest!("QTEST: root fell back to nvme");
                    }
                }
            }
        }
        if disk_root {
            if let Some(snapshot) = cmdline_value(cmdline, "snapshot") {
                if fs::rollback_snapshot(snapshot) {
                    crate::kqtest!("QTEST: cfs rollback {snapshot}");
                } else {
                    warn!(target: "cfs", "snapshot '{}' rollback failed", snapshot);
                }
            }
        }
        if !disk_root && !mount_initramfs() {
            warn!(target: "boot", "could not mount the initramfs");
        }
        splash::step(4, splash::MILESTONES);
        // Ring workers are part of the product runtime; the allocator and
        // scheduler stress suites are test-only.
        if !ring::init() {
            warn!(target: "ring", "ring worker threads not started");
        }
        #[cfg(feature = "selftest")]
        {
            // The full 10 000-iteration allocator stress is a test workload.
            let heap_stress_iterations =
                if cfg!(any(feature = "qtest-stress", feature = "qtest-soak")) {
                    10_000
                } else {
                    1_000
                };
            if !mm::heap::stress_test(heap_stress_iterations) {
                warn!(target: "heap", "heap stress test failed");
            }
            if !user_memory_self_test() {
                warn!(target: "vm", "user memory self-test failed");
            }
            if !phase4::run() {
                warn!(target: "sched", "Phase 4 self-tests failed");
            }
            if !process::self_test() {
                warn!(target: "process", "process self-test failed");
            }
            if !process::lifecycle_self_test() {
                warn!(target: "process", "lifecycle self-test failed");
            }
            if !cap::self_test() {
                warn!(target: "cap", "capability self-test failed");
            }
            if !syscall::self_test() {
                warn!(target: "syscall", "syscall self-test failed");
            }
            if !channel::self_test() {
                warn!(target: "channel", "channel self-test failed");
            }
            if !signal::self_test() {
                warn!(target: "signal", "signal self-test failed");
            }
            if !futex::self_test() {
                warn!(target: "futex", "futex self-test failed");
            }
            if !ring::self_test() {
                warn!(target: "ring", "ring self-test failed");
            }
            if !wait_many::self_test() {
                warn!(target: "wait", "wait_many self-test failed");
            }
        }
        #[cfg(feature = "qtest-soak")]
        {
            if stress::soak(300) {
                crate::kqtest!("QTEST: boot ok");
                cpu::isa_debug_exit(cpu::QTEST_BOOT_OK);
            }
            crate::kqtest!("QTEST: soak FAILED");
            cpu::halt_loop();
        }
        #[cfg(all(feature = "qtest-stress", not(feature = "qtest-soak")))]
        {
            let passed = stress::run();
            if passed {
                crate::kqtest!("QTEST: boot ok");
                cpu::isa_debug_exit(cpu::QTEST_BOOT_OK);
            }
            cpu::halt_loop();
        }
        #[cfg(feature = "qtest-smp-sched")]
        {
            let online = smp::online_count() as u32;
            if online < 2 {
                // Cross-CPU work cannot be exercised with one CPU; say so
                // explicitly so the matrix can treat the case as vacuous.
                crate::kqtest!("QTEST: smp sched skipped cpus={online}");
            } else {
                match smp::sched_self_test() {
                    Some(result)
                        if result.workers == online
                            && result.shared == u64::from(online) * 512
                            && result.calls >= 2 =>
                    {
                        crate::kqtest!(
                            "QTEST: smp sched ok workers={} shared={} calls={}",
                            result.workers,
                            result.shared,
                            result.calls,
                        );
                    }
                    other => warn!(target: "sched", "SMP scheduler self-test failed: {:?}", other),
                }
            }
        }
    }

    #[cfg(feature = "qtest-lockdep")]
    {
        crate::kqtest!("QTEST: lockdep probing");
        if lockdep::self_test() {
            crate::kqtest!("QTEST: lockdep inversion caught");
            cpu::isa_debug_exit(cpu::QTEST_LOCKDEP);
        } else {
            crate::kqtest!("QTEST: lockdep inversion NOT caught");
            cpu::isa_debug_exit(cpu::QTEST_PANIC);
        }
        cpu::halt_loop();
    }

    #[cfg(feature = "qtest-input")]
    {
        use centaur_input::KeyCode;
        crate::kqtest!("QTEST: input ready");
        if input::wait_for_presses(
            &[KeyCode::A, KeyCode::B, KeyCode::C, KeyCode::ArrowLeft],
            10_000,
        ) {
            crate::kqtest!("QTEST: input ok keys=4 irqs={}", input::irq_count());
            cpu::isa_debug_exit(cpu::QTEST_INPUT);
            cpu::halt_loop();
        }
        warn!(target: "input", "qtest input sequence was not observed");
    }

    #[cfg(feature = "qtest-usb-input")]
    {
        use centaur_input::KeyCode;
        if input::wait_for_presses(
            &[KeyCode::A, KeyCode::B, KeyCode::C, KeyCode::ArrowLeft],
            15_000,
        ) && xhci::mouse_moved() > 0
        {
            crate::kqtest!(
                "QTEST: usb input ok keys={} mouse={}",
                xhci::keyboard_events(),
                xhci::mouse_events()
            );
            cpu::isa_debug_exit(cpu::QTEST_USB_INPUT);
            cpu::halt_loop();
        }
        warn!(target: "xhci", "qtest USB input sequence was not observed");
    }

    #[cfg(feature = "qtest-usb-hub")]
    {
        use centaur_input::KeyCode;
        if input::wait_for_presses(&[KeyCode::A, KeyCode::B], 15_000) {
            crate::kqtest!("QTEST: usb hub ok keys={}", xhci::keyboard_events());
            cpu::isa_debug_exit(cpu::QTEST_USB_HUB);
            cpu::halt_loop();
        }
        warn!(target: "xhci", "qtest USB hub sequence was not observed");
    }

    #[cfg(feature = "qtest-virtio-blk")]
    {
        if virtio_blk::self_test() {
            cpu::isa_debug_exit(cpu::QTEST_VIRTIO_BLK);
            cpu::halt_loop();
        }
        warn!(target: "virtio-blk", "qtest virtio-blk self-test failed");
    }

    #[cfg(feature = "qtest-nvme")]
    {
        if nvme::self_test() {
            cpu::isa_debug_exit(cpu::QTEST_NVME);
            cpu::halt_loop();
        }
        warn!(target: "nvme", "qtest NVMe self-test failed");
    }

    #[cfg(feature = "qtest-ahci")]
    {
        if ahci::self_test() {
            cpu::isa_debug_exit(cpu::QTEST_AHCI);
            cpu::halt_loop();
        }
        warn!(target: "ahci", "qtest AHCI self-test failed");
    }

    #[cfg(any(
        feature = "qtest-net-arp",
        feature = "qtest-net-stack",
        feature = "qtest-net-tcp"
    ))]
    {
        match acpi.as_ref() {
            Some(acpi) => {
                let _ = pci::init(acpi);
                pci::register_driver(virtio_net::driver());
                let attached = pci::probe_drivers();
                info!(target: "driver", "{} PCI driver(s) attached for the net gate", attached);
                #[cfg(feature = "qtest-net-arp")]
                net::run_arp_qtest();
                #[cfg(feature = "qtest-net-stack")]
                net::run_stack_qtest();
                #[cfg(feature = "qtest-net-tcp")]
                net::run_tcp_qtest();
            }
            None => {
                crate::kqtest!("QTEST: net gate FAILED no ACPI");
                cpu::halt_loop();
            }
        }
    }

    #[cfg(feature = "qtest-shutdown")]
    {
        if fs::cfs_mounted() && !fs::flush() {
            warn!(target: "cfs", "flush before shutdown failed");
        }
        crate::kqtest!("QTEST: shutdown ok");
        power::shutdown();
    }

    #[cfg(feature = "qtest-negative")]
    {
        if negative::run() {
            cpu::isa_debug_exit(cpu::QTEST_NEGATIVE);
        } else {
            crate::kqtest!("QTEST: negative tests did not all fault");
            cpu::isa_debug_exit(cpu::QTEST_PANIC);
        }
        cpu::halt_loop();
    }

    #[cfg(feature = "qtest-bench")]
    {
        bench::run();
    }

    #[cfg(feature = "qtest-bootprofile")]
    {
        crate::kprintln!("BOOTPROFILE: hoofprint top events");
        let counts = hoofprint::top_counts::<10>();
        for (id, count) in counts {
            if count == 0 {
                continue;
            }
            crate::kprintln!(
                "BOOTPROFILE: id={} name={} count={}",
                id,
                hoofprint::name_of(id),
                count
            );
        }
        crate::kprintln!("BOOTPROFILE: done");
        cpu::isa_debug_exit(cpu::QTEST_BOOTPROFILE);
        cpu::halt_loop();
    }

    #[cfg(feature = "qtest-splash")]
    {
        if !splash::active() {
            crate::kqtest!("QTEST: splash FAILED inactive");
            cpu::isa_debug_exit(cpu::QTEST_PANIC);
            cpu::halt_loop();
        }
        splash::step(splash::MILESTONES, splash::MILESTONES);
        crate::kqtest!("QTEST: splash hold");
        splash::hold_ms(5_000);
        splash::handoff();
        splash::hold_ms(1_500);
        crate::kqtest!("QTEST: splash ok");
        cpu::isa_debug_exit(cpu::QTEST_SPLASH);
        cpu::halt_loop();
    }

    #[cfg(feature = "qtest-splash-panic")]
    {
        if !splash::active() {
            crate::kqtest!("QTEST: splash panic FAILED inactive");
            cpu::isa_debug_exit(cpu::QTEST_PANIC);
            cpu::halt_loop();
        }
        splash::step(splash::MILESTONES, splash::MILESTONES);
        crate::kqtest!("QTEST: splash panic active");
        splash::hold_ms(500);
        panic!("qtest splash panic");
    }

    #[cfg(feature = "qtest-stack-overflow")]
    {
        crate::mm::stack::trigger_overflow();
    }

    #[cfg(feature = "qtest-ro-page")]
    {
        if crate::mm::paging::probe_readonly_write() {
            crate::kqtest!("QTEST: ro page fault not taken");
            cpu::isa_debug_exit(cpu::QTEST_RO_PAGE);
            cpu::halt_loop();
        }
    }

    #[cfg(feature = "qtest-double-fault")]
    {
        info!(target: "qtest", "double-fault: corrupting the stack pointer");
        crate::kqtest!("QTEST: double-fault triggering");
        trap::raise_double_fault();
    }

    #[cfg(feature = "qtest-panic")]
    {
        info!(target: "qtest", "panic-expected: triggering");
        crate::kqtest!("QTEST: panic-expected");
        panic!("qtest panic-expected");
    }

    #[cfg(feature = "qtest-crash")]
    {
        crate::hoofprint::enable();
        crate::hoofprint::record_now(centaur_trace::events::SYSCALL_ENTER, [0x5154, 0, 0]);
        let _ = fs::flush();
        crate::kqtest!("QTEST: crash panic");
        panic!("qtest crash panic");
    }

    #[cfg(not(any(
        feature = "qtest-panic",
        feature = "qtest-double-fault",
        feature = "qtest-stack-overflow",
        feature = "qtest-ro-page",
        feature = "qtest-lockdep",
        feature = "qtest-net-arp",
        feature = "qtest-net-stack",
        feature = "qtest-net-tcp",
        feature = "qtest-negative",
        feature = "qtest-crash",
        feature = "qtest-splash",
        feature = "qtest-splash-panic"
    )))]
    {
        // Kernel self-tests are finished; start userland now so its threads do
        // not perturb the scheduler's strict alternation and fairness checks.
        if disk_root && !fs::start_writeback() {
            warn!(target: "cfs", "could not start the writeback thread");
        }
        // The kernel self-tests ran first so they cannot perturb userland
        // scheduling; reserve PID 1 for init once their processes are gone.
        info!(
            target: "boot",
            "starting userland with {} process(es) registered",
            process::process_count()
        );
        if process::process_count() == 0 {
            process::reset_next_pid();
        }
        #[cfg(feature = "selftest")]
        crate::kprintln!("BENCH: boot_to_init_ns={}", time::now_ns());
        splash::step(5, splash::MILESTONES);
        init_started = spawn_init_from_root();
        if !init_started {
            warn!(target: "boot", "no usable /bin/init on the root filesystem");
        }
        // QTEST marker, then exit QEMU via isa-debug-exit with value 0x10,
        // which QEMU turns into exit code (0x10 << 1) | 1 == 33. Without the
        // device attached this write is ignored and the kernel idles.
        // Let userland finish its boot self-tests and shut down before the
        // test harness exits QEMU. Without this the kernel's own exit races
        // every async demo and service start.
        if init_started {
            wait_for_init_exit();
        }
        if fs::cfs_mounted() && !fs::flush() {
            warn!(target: "cfs", "flush before exit failed");
        }
        #[cfg(feature = "qtest")]
        {
            crate::kqtest!("QTEST: boot ok");
            cpu::isa_debug_exit(cpu::QTEST_BOOT_OK);
        }
    }

    cpu::halt_loop();
}

/// Compute the physical extent and build the kernel address space.
fn build_page_tables(hhdm: u64) -> Option<crate::mm::paging::BootMapping> {
    let (executable_physical, executable_virtual) =
        EXECUTABLE_ADDRESS.response().map_or((0, 0), |response| {
            (response.physical_base, response.virtual_base)
        });
    let memmap = MEMORY_MAP.response()?;
    let framebuffer = framebuffer_map(hhdm, memmap);
    let mut highest = 0u64;
    for entry in memmap.entries() {
        use limine::memmap::{
            MEMMAP_ACPI_NVS, MEMMAP_ACPI_RECLAIMABLE, MEMMAP_BOOTLOADER_RECLAIMABLE,
            MEMMAP_EXECUTABLE_AND_MODULES, MEMMAP_FRAMEBUFFER, MEMMAP_USABLE,
        };
        // Only map physical ranges that the kernel can actually reference. The
        // memory map may describe a reserved hole at 1 TiB; blindly mapping to
        // the highest described address would create a terabyte of page tables.
        if matches!(
            entry.type_,
            MEMMAP_USABLE
                | MEMMAP_BOOTLOADER_RECLAIMABLE
                | MEMMAP_EXECUTABLE_AND_MODULES
                | MEMMAP_FRAMEBUFFER
                | MEMMAP_ACPI_RECLAIMABLE
                | MEMMAP_ACPI_NVS
        ) {
            let end = entry.base.checked_add(entry.length)?;
            highest = highest.max(end);
        }
    }
    crate::mm::paging::init(
        hhdm,
        executable_physical,
        executable_virtual,
        highest,
        framebuffer,
    )
}

/// Derive the framebuffer's physical range from Limine's response.
fn framebuffer_map(hhdm: u64, memmap: &MemmapResponse) -> Option<FramebufferMap> {
    use limine::memmap::MEMMAP_FRAMEBUFFER;

    let response = FRAMEBUFFER.response()?;
    let framebuffer = response.framebuffers().first()?;
    if framebuffer.address().is_null() {
        return None;
    }
    let virtual_address = framebuffer.address() as u64;
    let physical = if hhdm != 0 && virtual_address >= hhdm {
        virtual_address.checked_sub(hhdm)?
    } else {
        virtual_address
    };
    let size = framebuffer.size() as u64;
    let end = physical.checked_add(size)?;
    let known = memmap.entries().iter().any(|entry| {
        entry.type_ == MEMMAP_FRAMEBUFFER
            && entry.base <= physical
            && entry.base + entry.length >= end
    });
    if !known {
        warn!(
            target: "paging",
            "framebuffer {:#x}-{:#x} is not described by a MEMMAP_FRAMEBUFFER entry",
            physical,
            end
        );
    }
    Some(FramebufferMap { physical, size })
}

/// Validate and construct the framebuffer console.
///
/// `base` overrides Limine's virtual address (used after the switch to render
/// through the write-combining window). Any failure is reported on serial and
/// leaves the kernel with serial-only output; a broken framebuffer must never
/// prevent boot.
fn attach_framebuffer(serial: &mut SerialPort, base: Option<usize>) -> Option<FbConsole> {
    let response = FRAMEBUFFER.response()?;
    let framebuffer = response.framebuffers().first()?;
    let result = match base {
        Some(base) => FbConsole::from_limine_at(framebuffer, Some(base)),
        None => FbConsole::from_limine(framebuffer),
    };
    match result {
        Ok(console) => Some(console),
        Err(error) => {
            let _ = writeln!(
                serial,
                "warning: framebuffer disabled: {} (bpp={}, pitch={})",
                error.message(),
                framebuffer.bpp,
                framebuffer.pitch,
            );
            None
        }
    }
}

/// Rebuild the framebuffer console on the write-combining mapping.
fn rebuild_framebuffer() {
    if crate::mm::paging::framebuffer_size() == 0 {
        return;
    }
    let base = crate::mm::paging::framebuffer_base();
    let Some(framebuffer) = attach_framebuffer_at(base as usize) else {
        return;
    };
    console::with(|console| console.set_fb(Some(framebuffer)));
}

/// Like [`attach_framebuffer`] but without a serial fallback.
fn attach_framebuffer_at(base: usize) -> Option<FbConsole> {
    let response = FRAMEBUFFER.response()?;
    let framebuffer = response.framebuffers().first()?;
    FbConsole::from_limine_at(framebuffer, Some(base)).ok()
}

/// Exercise user address spaces, demand-zero faults, and the exception-table
/// usercopy path.
#[cfg(feature = "selftest")]
fn user_memory_self_test() -> bool {
    use centaur_mm::paging::Permissions;
    use centaur_mm::VirtAddr;

    let Some(space) = mm::address_space::AddressSpace::new_user() else {
        return false;
    };
    let base = 0x1000_0000u64;
    let ro_page = base + 2 * centaur_mm::PAGE_SIZE;
    let Some(base_address) = VirtAddr::try_new(base) else {
        return false;
    };
    let Some(ro_address) = VirtAddr::try_new(ro_page) else {
        return false;
    };
    if space
        .map_anon(
            base_address,
            2 * centaur_mm::PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .is_err()
    {
        return false;
    }
    if space
        .map_anon(
            ro_address,
            centaur_mm::PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .is_err()
    {
        return false;
    }
    if space
        .protect(ro_address, centaur_mm::PAGE_SIZE, Permissions::user_read())
        .is_err()
    {
        return false;
    }
    if !space.with_vmas(|vmas| vmas.iter().any(|vma| vma.start == ro_page)) {
        return false;
    }
    if !mm::address_space::install(space) {
        return false;
    }

    let payload = b"centaur user copy";
    let mut passed = mm::address_space::is_installed();
    passed &= mm::usercopy::copy_to_user(base + 16, payload).is_ok();
    let mut buffer = [0u8; 32];
    passed &= mm::usercopy::copy_from_user(&mut buffer[..payload.len()], base + 16).is_ok();
    passed &= &buffer[..payload.len()] == payload.as_slice();
    passed &= mm::address_space::with_current(|space| {
        space.translate(VirtAddr::new_unchecked(base)).is_some()
    })
    .unwrap_or(false);

    let mut bad = [0u8; 8];
    passed &= mm::usercopy::copy_from_user(&mut bad, 0x10).is_err();
    passed &= mm::usercopy::copy_to_user(ro_page, b"x").is_err();
    passed &= mm::usercopy::copy_from_user(&mut bad, 0xFFFF_8000_0000_0000).is_err();
    passed &= mm::address_space::with_current(|space| {
        space
            .unmap(VirtAddr::new_unchecked(base), centaur_mm::PAGE_SIZE)
            .is_ok()
    })
    .unwrap_or(false);
    passed &= mm::usercopy::copy_from_user(&mut bad, base).is_err();

    mm::address_space::uninstall();
    passed &= !mm::address_space::is_installed();
    if passed {
        crate::kqtest!("QTEST: address space ok");
        crate::kqtest!("QTEST: demand-zero ok");
        crate::kqtest!("QTEST: usercopy EFAULT");
    }
    passed
}

/// Wait until PID 1 exits (or a 600 s safety timeout elapses).
///
/// The kernel no longer races userland to the debug-exit port: the boot
/// self-tests, async demo, and service-manager work all happen inside PID 1.
fn wait_for_init_exit() {
    use core::sync::atomic::{AtomicU64, Ordering};
    static WAITED_MS: AtomicU64 = AtomicU64::new(0);
    WAITED_MS.store(0, Ordering::Relaxed);
    while !process::is_zombie(1) {
        if WAITED_MS.fetch_add(1, Ordering::Relaxed) >= 600_000 {
            warn!(target: "boot", "PID 1 did not exit within 600 s");
            return;
        }
        sched::sleep_ns(1_000_000);
    }
}

/// Mount the `initramfs.cpio` boot module as the tmpfs root.
///
/// This must run before bootloader-reclaimable memory is reused: the module
/// bytes live there. The archive is parsed into a tmpfs, and PID 1 is spawned
/// later from `/bin/init` through the same capability path a disk root uses.
fn mount_initramfs() -> bool {
    let Some(response) = MODULES.response() else {
        warn!(target: "boot", "no boot modules; cannot load init");
        return false;
    };
    let Some(module) = response
        .modules()
        .iter()
        .find(|module| module.path().contains("initramfs"))
    else {
        warn!(target: "boot", "no initramfs module found");
        return false;
    };
    if !fs::init_from_cpio(module.data()) {
        warn!(target: "boot", "could not mount the initramfs");
        return false;
    }
    #[cfg(feature = "selftest")]
    if !fs::self_test() {
        warn!(target: "boot", "initramfs self-test failed");
        return false;
    }
    true
}

/// Spawn `/bin/init` from whichever filesystem is the current root.
fn spawn_init_from_root() -> bool {
    let Some(root_handle) = fs::root_handle() else {
        warn!(target: "boot", "root filesystem has no root node");
        return false;
    };
    let init_file =
        match root_handle.open_at("bin/init", 0, centaur_cap::Rights::READ, fs::mounts()) {
            Ok(file) => file,
            Err(error) => {
                warn!(target: "boot", "cannot open /bin/init: {:?}", error);
                return false;
            }
        };
    info!(
        target: "boot",
        "reading /bin/init size={}",
        init_file.node().stat().size
    );
    let bytes = match fs::read_all(init_file.node()) {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!(target: "boot", "cannot read /bin/init: {:?}", error);
            return false;
        }
    };
    let mut caps = alloc::vec![(
        crate::kobject::KernelObject::File(alloc::sync::Arc::clone(&root_handle)),
        fs::root_rights(),
    )];
    // Install the input capability *before* PID 1 becomes runnable. Granting it
    // after the spawn raced against PID 1 opening files on another CPU, which
    // moved the slot and generation and made userland's scan fail under KVM.
    caps.push((
        crate::kobject::KernelObject::Input(input::device()),
        centaur_cap::Rights::READ | centaur_cap::Rights::WAIT,
    ));
    match process::spawn_from_elf_with_caps(&bytes, "init", &[], &[], &caps) {
        Some(pid) => {
            info!(
                target: "boot",
                "loaded init from root as PID {pid} (root handle 0, input handle 1, {} bytes)",
                bytes.len()
            );
            true
        }
        None => {
            warn!(target: "boot", "failed to load init from the root filesystem");
            false
        }
    }
}

/// Return the value of `key=` in a space-separated kernel command line.
fn cmdline_value<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    for word in cmdline.split_ascii_whitespace() {
        if let Some((name, value)) = word.split_once('=') {
            if name == key && !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Human-readable name for a Limine memory-map entry type.
fn memmap_type(type_: u64) -> &'static str {
    use limine::memmap::{
        MEMMAP_ACPI_NVS, MEMMAP_ACPI_RECLAIMABLE, MEMMAP_BAD_MEMORY, MEMMAP_BOOTLOADER_RECLAIMABLE,
        MEMMAP_EXECUTABLE_AND_MODULES, MEMMAP_FRAMEBUFFER, MEMMAP_MAPPED_RESERVED, MEMMAP_RESERVED,
        MEMMAP_USABLE,
    };
    match type_ {
        MEMMAP_USABLE => "usable",
        MEMMAP_RESERVED => "reserved",
        MEMMAP_ACPI_RECLAIMABLE => "acpi-reclaimable",
        MEMMAP_ACPI_NVS => "acpi-nvs",
        MEMMAP_BAD_MEMORY => "bad-memory",
        MEMMAP_BOOTLOADER_RECLAIMABLE => "bootloader-reclaimable",
        MEMMAP_EXECUTABLE_AND_MODULES => "kernel-and-modules",
        MEMMAP_FRAMEBUFFER => "framebuffer",
        MEMMAP_MAPPED_RESERVED => "mapped-reserved",
        _ => "unknown",
    }
}
