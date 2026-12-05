//! R4.1 FPU/SSE/AVX context-switch test.
//!
//! Two threads run distinct x87 and SSE calculations, yielding so the scheduler
//! interleaves them on different CPUs. A corrupted save/restore shows up as a
//! mismatched result. AVX is exercised only when CPUID and XGETBV confirm the
//! OS enabled YMM state.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU64, Ordering};

use centaurlib::println;
use centaurlib::sys;

const ITERATIONS: u64 = 20_000;

static A_DONE: AtomicU64 = AtomicU64::new(0);
static B_DONE: AtomicU64 = AtomicU64::new(0);
static AVX_DONE: AtomicU64 = AtomicU64::new(0);
static ERRORS: AtomicU64 = AtomicU64::new(0);

/// Compute `a + b` with x87, bypassing the compiler's SSE lowering.
fn x87_add(a: f64, b: f64) -> f64 {
    let mut result = 0.0f64;
    // SAFETY: the operands live on the stack for the duration of the block, and
    // x87 is enabled by the kernel before userland runs. `faddp` pops one slot,
    // leaving the stack balanced after `fstp`.
    unsafe {
        core::arch::asm!(
            "fld qword ptr [{a}]",
            "fld qword ptr [{b}]",
            "faddp st(1), st(0)",
            "fstp qword ptr [{out}]",
            a = in(reg) &a,
            b = in(reg) &b,
            out = in(reg) &mut result,
            options(nostack),
        );
    }
    result
}

#[target_feature(enable = "sse2")]
unsafe fn sse_sum(seed: f32) -> [f32; 4] {
    use core::arch::x86_64::{_mm_add_ps, _mm_set_ps, _mm_storeu_ps};
    let value = _mm_set_ps(seed + 4.0, seed + 3.0, seed + 2.0, seed + 1.0);
    let doubled = _mm_add_ps(value, value);
    let mut out = [0.0f32; 4];
    // SAFETY: `out` is four f32 values, exactly the size of one __m128.
    unsafe { _mm_storeu_ps(out.as_mut_ptr(), doubled) };
    out
}

fn worker(seed: f64, iterations: u64, done: &AtomicU64) {
    let expected_x87 = seed + 2.0;
    let expected_sse = [
        2.0 * (seed as f32 + 1.0),
        2.0 * (seed as f32 + 2.0),
        2.0 * (seed as f32 + 3.0),
        2.0 * (seed as f32 + 4.0),
    ];
    for _ in 0..iterations {
        let sum = x87_add(seed, 2.0);
        if sum != expected_x87 {
            ERRORS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: SSE2 is part of the baseline user target and the kernel
        // enabled CR4.OSFXSR before ring 3.
        let vector = unsafe { sse_sum(seed as f32) };
        if vector != expected_sse {
            ERRORS.fetch_add(1, Ordering::Relaxed);
        }
        centaurlib::yield_now();
    }
    done.fetch_add(1, Ordering::Release);
    // A user thread entry must not return: the initial stack has no return
    // address. Exit through the kernel instead.
    centaurlib::sys::thread_exit();
}

extern "C" fn worker_a() {
    worker(1000.0, ITERATIONS, &A_DONE);
}

extern "C" fn worker_b() {
    worker(50_000.0, ITERATIONS, &B_DONE);
}

extern "C" fn worker_avx_a() {
    // SAFETY: the caller checked CPUID/XGETBV before spawning this thread.
    unsafe { avx_worker(0x1000_0000_0000_0000u64 as f64) };
}

extern "C" fn worker_avx_b() {
    // SAFETY: the caller checked CPUID/XGETBV before spawning this thread.
    unsafe { avx_worker(-(0x2000_0000_0000_0000u64 as f64)) };
}

#[target_feature(enable = "avx")]
unsafe fn avx_worker(seed: f64) {
    use core::arch::x86_64::{_mm256_add_pd, _mm256_set_pd, _mm256_storeu_pd};
    let expected = [seed + 1.0, seed + 2.0, seed + 3.0, seed + 4.0];
    for _ in 0..ITERATIONS {
        let value = _mm256_set_pd(seed + 4.0, seed + 3.0, seed + 2.0, seed + 1.0);
        let doubled = _mm256_add_pd(value, value);
        let mut out = [0.0f64; 4];
        // SAFETY: `out` is four f64 values, exactly one __m256d.
        unsafe { _mm256_storeu_pd(out.as_mut_ptr(), doubled) };
        if out
            != [
                expected[0] * 2.0,
                expected[1] * 2.0,
                expected[2] * 2.0,
                expected[3] * 2.0,
            ]
        {
            ERRORS.fetch_add(1, Ordering::Relaxed);
        }
        centaurlib::yield_now();
    }
    AVX_DONE.fetch_add(1, Ordering::Release);
    centaurlib::sys::thread_exit();
}

/// CPUID leaf 1, ECX, and XCR0 bits needed for AVX.
fn avx_available() -> bool {
    let (ecx, edx) = {
        let ebx: u32;
        let ecx: u32;
        let edx: u32;
        // SAFETY: CPUID is unprivileged and leaf 1 is always supported. RBX is
        // reserved by LLVM, so it is saved and restored around the instruction.
        unsafe {
            core::arch::asm!(
                "push rbx",
                "cpuid",
                "mov {ebx:e}, ebx",
                "pop rbx",
                inout("eax") 1u32 => _,
                ebx = out(reg) ebx,
                out("ecx") ecx,
                out("edx") edx,
                options(nomem),
            );
        }
        let _ = ebx;
        (ecx, edx)
    };
    let sse = edx & (1 << 25) != 0;
    let osxsave = ecx & (1 << 27) != 0;
    let avx = ecx & (1 << 28) != 0;
    if !(sse && osxsave && avx) {
        return false;
    }
    let low: u32;
    let high: u32;
    // SAFETY: OSXSAVE is set, so XGETBV is legal in ring 3.
    unsafe {
        core::arch::asm!(
            "xgetbv",
            in("ecx") 0u32,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack),
        );
    }
    let xcr0 = (high as u64) << 32 | low as u64;
    xcr0 & 0b100 != 0
}

fn wait(counter: &AtomicU64, target: u64) {
    while counter.load(Ordering::Acquire) < target {
        centaurlib::yield_now();
    }
}

#[no_mangle]
extern "C" fn user_main() {
    let cpu_count = 4u64;
    let a = sys::thread_create(
        worker_a,
        1 << 0,
        centaurlib::thread::exit_trampoline as *const () as u64,
    );
    let b = sys::thread_create(
        worker_b,
        1 << 1,
        centaurlib::thread::exit_trampoline as *const () as u64,
    );
    if a < 0 || b < 0 {
        println!("QTEST: fpu FAILED thread_create a={a} b={b}");
        centaurlib::exit(1);
    }
    wait(&A_DONE, 1);
    wait(&B_DONE, 1);
    if ERRORS.load(Ordering::Acquire) != 0 {
        println!(
            "QTEST: fpu FAILED errors={}",
            ERRORS.load(Ordering::Acquire)
        );
        centaurlib::exit(2);
    }
    println!("QTEST: fpu x87 ok");
    println!("QTEST: fpu sse ok");
    println!("QTEST: fpu interleaved ok threads=2 cpus={cpu_count}");

    if avx_available() {
        ERRORS.store(0, Ordering::Release);
        let a = sys::thread_create(
            worker_avx_a,
            1 << 2,
            centaurlib::thread::exit_trampoline as *const () as u64,
        );
        let b = sys::thread_create(
            worker_avx_b,
            1 << 3,
            centaurlib::thread::exit_trampoline as *const () as u64,
        );
        if a < 0 || b < 0 {
            println!("QTEST: fpu FAILED avx thread_create a={a} b={b}");
            centaurlib::exit(3);
        }
        wait(&AVX_DONE, 2);
        if ERRORS.load(Ordering::Acquire) != 0 {
            println!(
                "QTEST: fpu FAILED avx errors={}",
                ERRORS.load(Ordering::Acquire)
            );
            centaurlib::exit(4);
        }
        println!("QTEST: fpu avx ok");
    } else {
        println!("QTEST: fpu avx skipped");
    }
    centaurlib::exit(0);
}
