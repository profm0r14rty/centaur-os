//! CentaurOS build/test/run tooling.
//!
//! `xtask` is a thin, dependency-free wrapper around `cargo`, `xorriso`,
//! `limine`, and `qemu-system-x86_64`. It exists so the kernel (which needs a
//! custom target, `-Zbuild-std`, and a bespoke ISO layout) can be built and
//! exercised with a single, well-known set of commands.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod firmware;

/// Name of the custom target JSON, relative to the workspace root.
const KERNEL_TARGET: &str = "targets/x86_64-centaur-kernel.json";
/// Name of the userland target JSON, relative to the workspace root.
const USER_TARGET: &str = "targets/x86_64-centaur-user.json";
/// Crates built for the kernel via `-Zbuild-std`.
const BUILD_STD: &str = "core,alloc,compiler_builtins";
/// Features enabled on the `compiler_builtins` crate (provides memcpy & co).
const BUILD_STD_FEATURES: &str = "compiler-builtins-mem";
/// Staging directory for the ISO contents.
const ISO_ROOT: &str = "iso_root";
/// Output ISO image, relative to the workspace root.
const ISO_OUTPUT: &str = "centaur.iso";
/// Name of the kernel binary and of the crate.
const KERNEL_BIN: &str = "chiron";
/// Fixed product shell prompt used by the product qtests.
const PRODUCT_PROMPT: &str = "centaur> ";
/// Name of the userland `init` binary.
const INIT_BIN: &str = "init";
/// Every core utility built from `userland/tools`.
/// Utilities and services shipped in a product image.
const PRODUCT_BINS: &[&str] = &[
    "ls",
    "cat",
    "echo",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "stat",
    "ps",
    "free",
    "uptime",
    "uname",
    "hwinfo",
    "date",
    "clear",
    "hexdump",
    "snapshot",
    "shutdown",
    "reboot",
    "ed",
    "centaurfetch",
    "logd",
    "logcat",
    "shell",
    "cen",
    "ping",
    "ifconfig",
    "fetch",
    "ncat",
    "chttpd",
    "trace",
    "crashlog",
    "grep",
    "sort",
    "uniq",
    "wc",
    "head",
    "tail",
    "cut",
    "tr",
    "diff",
    "find",
    "tree",
    "du",
    "df",
    "which",
    "less",
    "env",
    "sleep",
    "kill",
    "watch",
    "carc",
    "ctop",
];

/// Every core utility built from `userland/tools` for test images.
const USER_BINS: &[&str] = &[
    "ls",
    "cat",
    "echo",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "stat",
    "ps",
    "free",
    "uptime",
    "uname",
    "hwinfo",
    "date",
    "clear",
    "hexdump",
    "snapshot",
    "shutdown",
    "reboot",
    "ed",
    "centaurfetch",
    "logd",
    "logcat",
    "captest",
    "crasher",
    "shell",
    "cen",
    "ping",
    "ifconfig",
    "fetch",
    "ncat",
    "chttpd",
    "sysfuzz",
    "trace",
    "crashlog",
    "bench",
    "fsstress",
    "r4fpu",
    "r4smp",
    "r4kill",
    "r4spin",
    "r5test",
    "r6pipe",
    "threadret",
    "grep",
    "sort",
    "uniq",
    "wc",
    "head",
    "tail",
    "cut",
    "tr",
    "diff",
    "find",
    "tree",
    "du",
    "df",
    "which",
    "less",
    "env",
    "sleep",
    "kill",
    "watch",
    "carc",
    "ctop",
];

/// Include `/etc/interactive`, so init starts the shell service.
static INTERACTIVE_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/poweroff`, so init powers the machine off after the tests.
static POWEROFF_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/nettest`, so init exercises ping/fetch/ifconfig and chttpd.
static NETTEST_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/sysfuzz`, so init runs the five-minute syscall fuzzer.
static SYSFUZZ_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/tracetest`, so init runs the Hoofprint tool suite.
static TRACETEST_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/bench`, so init runs the userland benchmark suite.
static BENCH_ISO: AtomicBool = AtomicBool::new(false);
/// Make the snapshot-rollback entry the default Limine entry.
static ROLLBACK_ISO: AtomicBool = AtomicBool::new(false);
/// Boot the default entry with `root=ahci` (the CentaurFS-on-AHCI case).
static AHCI_ROOT_ISO: AtomicBool = AtomicBool::new(false);
/// Override the Limine command line for one qtest boot.
static QTEST_CMDLINE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// Include `/etc/r4fpu`, so init runs the x87/SSE interleave test.
static R4FPU_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/r4fpu-avx`, so init runs the AVX variant.
static R4FPU_AVX_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/r4smp`, so init runs the four-thread/futex/TLB test.
static R4SMP_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/r4kill`, so init runs the limit/kill/baseline suite.
static R4KILL_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/r5`, so init runs the subtree/revocation/scope suite.
static R5_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/r6pipe`, so init runs the pipe/structured-stream suite.
static R6PIPE_ISO: AtomicBool = AtomicBool::new(false);
/// Include `/etc/threadret`, so init runs the returning-thread regression.
static THREADRET_ISO: AtomicBool = AtomicBool::new(false);
/// CPU count for the next `qtest` case (`qtest --smp N`).
static QTEST_SMP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
/// Whether `--smp` was supplied explicitly (so a case default cannot override it).
static QTEST_SMP_GIVEN: AtomicBool = AtomicBool::new(false);
/// ISO path override for `run`, `iso --output`, and `qtest --iso`.
static ISO_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);
/// When set, `qtest` boots this ISO instead of rebuilding one.
static QTEST_ISO: Mutex<Option<PathBuf>> = Mutex::new(None);
/// Explicit `qtest --accel` override, or `None` for the host default.
static QTEST_ACCEL: Mutex<Option<Accel>> = Mutex::new(None);
/// Explicit `qtest --cpu` override, or `None` for each case's default.
static QTEST_CPU: Mutex<Option<String>> = Mutex::new(None);
/// Whether the multi-combination matrix is running.
static QTEST_MATRIX_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Effective accelerator/CPU/SMP of the most recent QEMU boot, for reports.
static QTEST_LAST_CONTEXT: Mutex<Option<(String, String, u32)>> = Mutex::new(None);
/// Upper bound (seconds) applied to every QEMU deadline in the current case.
/// Zero means "use the case's own timeout".
static QTEST_TIMEOUT_CAP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Every qtest run in this process, used for the JSON/JUnit reports.
static CASE_RECORDS: Mutex<Vec<CaseRecord>> = Mutex::new(Vec::new());

/// The ISO QEMU should boot: `--iso`/`--output`, or the default path.
fn current_iso() -> PathBuf {
    QTEST_ISO
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| ISO_OVERRIDE.lock().ok().and_then(|guard| guard.clone()))
        .unwrap_or_else(|| root().join(ISO_OUTPUT))
}

/// QEMU accelerator selected for a boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Accel {
    /// Hardware virtualisation through `/dev/kvm`.
    Kvm,
    /// QEMU's portable emulator.
    Tcg,
}

impl Accel {
    /// Uppercase label used in result lines.
    fn label(self) -> &'static str {
        match self {
            Accel::Kvm => "KVM",
            Accel::Tcg => "TCG",
        }
    }

    /// Argument passed to QEMU's `-accel`.
    fn qemu_spec(self) -> &'static str {
        match self {
            Accel::Kvm => "kvm",
            Accel::Tcg => "tcg",
        }
    }

    /// Parse the first component of an `--accel` value.
    fn parse(value: &str) -> Option<Self> {
        match value.split(',').next()? {
            "kvm" => Some(Accel::Kvm),
            "tcg" => Some(Accel::Tcg),
            _ => None,
        }
    }
}

/// Whether this host can actually open `/dev/kvm`.
fn kvm_usable() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

/// Default accelerator: KVM when usable, otherwise TCG. Never silent.
fn default_accel() -> Accel {
    if kvm_usable() {
        println!("xtask: accelerator: KVM (/dev/kvm is usable)");
        Accel::Kvm
    } else {
        println!("xtask: accelerator: TCG (/dev/kvm is unavailable)");
        Accel::Tcg
    }
}

/// Apply the per-case timeout cap from `tests/ci-core.txt`, if one is set.
fn capped_timeout(requested: u64) -> u64 {
    let cap = QTEST_TIMEOUT_CAP.load(Ordering::Relaxed);
    if cap == 0 {
        requested
    } else {
        requested.min(cap)
    }
}

/// QEMU configuration shared by `run` and `qtest`.
struct RunConfig {
    bios: bool,
    headless: bool,
    gdb: bool,
    memory_mb: u32,
    smp: u32,
    accel: Accel,
    cpu: Option<String>,
}

/// Absolute path to the workspace root (the parent of the `xtask` crate).
fn root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(Path::new("/")).to_path_buf()
}

/// Directory holding the Limine boot binaries.
fn limine_dir() -> PathBuf {
    match env::var("LIMINE_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("/usr/share/limine"),
    }
}

/// Run a command in the workspace root with owned arguments, inheriting stdio.
fn run_owned(program: &str, args: &[String]) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .current_dir(root())
        .status()
        .map_err(|e| format!("failed to run `{program}`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{program}` exited with status {status}"))
    }
}

/// Run a command in the workspace root with borrowed arguments.
fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run_owned(program, &owned)
}

/// Run a cargo subcommand against the workspace default members (host).
fn cargo(args: &[&str]) -> Result<(), String> {
    run("cargo", args)
}

/// Run a cargo subcommand against the kernel crate using the custom target.
fn kernel(subcommand: &str, extra: &[&str], features: &[&str]) -> Result<(), String> {
    kernel_in(None, subcommand, extra, features)
}

/// Kernel build with an optional isolated Cargo target directory.
fn kernel_in(
    target_dir: Option<&Path>,
    subcommand: &str,
    extra: &[&str],
    features: &[&str],
) -> Result<(), String> {
    let mut args = vec![
        subcommand.to_string(),
        "-p".to_string(),
        KERNEL_BIN.to_string(),
        "-Zjson-target-spec".to_string(),
        "--target".to_string(),
        KERNEL_TARGET.to_string(),
        format!("-Zbuild-std={BUILD_STD}"),
        format!("-Zbuild-std-features={BUILD_STD_FEATURES}"),
    ];
    if !features.is_empty() {
        args.push("--features".to_string());
        args.push(features.join(","));
    }
    args.extend(extra.iter().map(|s| s.to_string()));
    // Stack-smashing protection is a codegen flag, so it has to reach rustc
    // through RUSTFLAGS. `strong` instruments every function with a local array
    // or an address-taken local, which covers the kernel's variable-length and
    // parser buffers without paying for a canary in every leaf function.
    let mut rustflags = env::var("RUSTFLAGS").unwrap_or_default();
    if !rustflags.is_empty() {
        rustflags.push(' ');
    }
    rustflags.push_str("-Zstack-protector=strong");
    let mut command = Command::new("cargo");
    command
        .args(&args)
        .env("RUSTFLAGS", rustflags)
        .env("CENTAUR_BUILD_ID", build_id())
        .current_dir(root());
    if let Some(dir) = target_dir {
        command.env("CARGO_TARGET_DIR", dir);
    }
    let status = command
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("cargo exited with status {status}"))
    }
}

/// Userland build with explicit features and an optional isolated target dir.
fn userland_package_in(
    target_dir: Option<&Path>,
    package: &str,
    subcommand: &str,
    extra: &[&str],
    features: &[&str],
) -> Result<(), String> {
    let mut args = vec![
        subcommand.to_string(),
        "-p".to_string(),
        package.to_string(),
        "-Zjson-target-spec".to_string(),
        "--target".to_string(),
        USER_TARGET.to_string(),
        format!("-Zbuild-std={BUILD_STD}"),
        format!("-Zbuild-std-features={BUILD_STD_FEATURES}"),
    ];
    if !features.is_empty() {
        args.push("--features".to_string());
        args.push(features.join(","));
    }
    args.extend(extra.iter().map(|s| s.to_string()));
    let mut command = Command::new("cargo");
    command
        .args(&args)
        .env("CENTAUR_BUILD_ID", build_id())
        .current_dir(root());
    if let Some(dir) = target_dir {
        command.env("CARGO_TARGET_DIR", dir);
    }
    let status = command
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("cargo exited with status {status}"))
    }
}

/// Print a step banner so gate output is easy to skim.
fn step(name: &str) {
    println!("=== {name} ===");
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    // `bisect-case` is also used by `git bisect run`, where the exit status is
    // the bisect verdict. Handle it before the generic error path so it can
    // return 0/1/125 instead of 1 for every failure.
    if args.first().map(String::as_str) == Some("bisect-case") {
        std::process::exit(bisect_case(&args[1..]));
    }
    if let Err(e) = dispatch(&args) {
        eprintln!("xtask error: {e}");
        std::process::exit(1);
    }
}

/// Commit that closed Phase R3. Used by the printed bisect plan.
const R3_COMMIT: &str = "1499079";

/// `bisect-case <case> [--smp N]` — build this checkout and run one case.
///
/// Exit status is the `git bisect run` contract: 0 means the case passed, 1
/// means it ran and failed, and 125 means the checkout could not be built (or
/// the case is unknown), so bisect should skip it. KVM is mandatory.
fn bisect_case(args: &[String]) -> i32 {
    let mut case: Option<String> = None;
    let mut smp = 1u32;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--smp" => {
                index += 1;
                let Some(value) = args.get(index).and_then(|value| value.parse().ok()) else {
                    eprintln!("bisect-case: --smp requires a number");
                    return 125;
                };
                smp = value;
            }
            flag if flag.starts_with("--") => {
                eprintln!("bisect-case: unknown flag `{flag}`");
                return 125;
            }
            value => {
                if case.replace(value.to_string()).is_some() {
                    eprintln!("bisect-case: exactly one case name is required");
                    return 125;
                }
            }
        }
        index += 1;
    }
    let Some(case) = case else {
        eprintln!("usage: cargo xtask bisect-case <case> [--smp N]");
        return 125;
    };
    if case_function(&case).is_none() {
        eprintln!("bisect-case: unknown qtest case `{case}`");
        return 125;
    }
    if !kvm_usable() {
        eprintln!("bisect-case: /dev/kvm is not usable; skip this revision");
        return 125;
    }
    if let Ok(mut guard) = QTEST_ACCEL.lock() {
        *guard = Some(Accel::Kvm);
    }
    QTEST_SMP.store(smp, Ordering::Relaxed);
    QTEST_SMP_GIVEN.store(true, Ordering::Relaxed);
    if let Ok(mut guard) = QTEST_CPU.lock() {
        *guard = None;
    }

    // Build once up front so a compiler failure is distinguishable from a test
    // failure. The case itself may rebuild with its own feature set.
    step(&format!("bisect-case: build ({case}, KVM, -smp {smp})"));
    if let Err(error) = iso_test(&[]) {
        eprintln!("bisect-case: cannot build this checkout: {error}");
        return 125;
    }
    if let Ok(mut guard) = QTEST_ISO.lock() {
        *guard = None;
    }

    match run_case_recorded(&case, 1) {
        Ok(()) => {
            println!("bisect-case: PASS {case} (KVM, -smp {smp})");
            0
        }
        Err(error) => {
            eprintln!("bisect-case: FAIL {case} (KVM, -smp {smp}): {error}");
            1
        }
    }
}

/// Print the commands for a `git bisect` run from R3 to the current HEAD.
fn print_bisect_plan() {
    println!("commits since R3 ({R3_COMMIT}):");
    let _ = Command::new("git")
        .args(["log", "--oneline", &format!("{R3_COMMIT}..HEAD")])
        .current_dir(root())
        .status();
    println!();
    println!("Run (do not run these for me):");
    println!("  git bisect start HEAD {R3_COMMIT}");
    println!("  git bisect run cargo xtask bisect-case cfs-full");
    println!("  git bisect reset");
    println!("  git bisect start HEAD {R3_COMMIT}");
    println!("  git bisect run cargo xtask bisect-case net-http");
    println!("  git bisect reset");
    println!();
    println!("If an intermediate checkout predates `bisect-case`, build the runner");
    println!("once at HEAD and run the prebuilt binary instead:");
    println!("  cargo build -p xtask --release");
    println!("  git bisect run target/release/xtask bisect-case cfs-full");
}

fn dispatch(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("build") => build(&args[1..]),
        Some("fmt") => fmt(),
        Some("clippy") => clippy(),
        Some("test") => test(),
        Some("check") => check(),
        Some("product-check") => product_check(),
        Some("ci-check") => ci_check(),
        Some("ci-qtest") => ci_qtest(),
        Some("ci-qtest-core") => ci_qtest_core(),
        Some("ci-qtest-full-tcg") => ci_qtest_full_tcg(),
        Some("ci-miri") => ci_miri(),
        Some("ci-miri-fast") => ci_miri_fast(),
        Some("ci-miri-full") => ci_miri_full(),
        Some("ci-supply-chain") => ci_supply_chain(),
        Some("ci-docs") => ci_docs(),
        Some("ci-linkcheck-external") => ci_linkcheck_external(),
        Some("ci-fuzz-smoke") => ci_fuzz_smoke(&args[1..]),
        Some("ci-bench") => ci_bench(&args[1..]),
        Some("ci-bench-schema") => ci_bench_schema(),
        Some("ci-release-dry-run") => ci_release_dry_run(&args[1..]),
        Some("ci-container") => ci_container(&args[1..]),
        Some("ci-doctor") => ci_doctor(&args[1..]),
        Some("doctor") => doctor(&args[1..]),
        Some("iso") => iso(&args[1..]),
        Some("run") => run_qemu(&args[1..]),
        Some("qtest") => qtest(&args[1..]),
        Some("phase-gate") => phase_gate(&args[1..]),
        Some("bisect-plan") => {
            print_bisect_plan();
            Ok(())
        }
        Some("abi-check") => abi_check(),
        Some("soak") => soak(&args[1..]),
        Some("crash-loop") => crash_loop(&args[1..]),
        Some("loom") => loom(),
        Some("audit-unsafe") => audit_unsafe(),
        Some("disk") => disk(&args[1..]),
        Some("mkdisk") => mkdisk(&args[1..]),
        Some("bench") => bench(&args[1..]),
        Some("symbolize") => symbolize(&args[1..]),
        Some("gen-syscall-docs") => gen_syscall_docs(&args[1..]),
        Some("gen-utility-docs") => gen_utility_docs(&args[1..]),
        Some("docs") => docs(&args[1..]),
        Some("linkcheck") => linkcheck(),
        Some("brand-check") => brand_check(),
        Some("release") => release(&args[1..]),
        _ => {
            eprintln!(
                "usage: cargo xtask <build|fmt|clippy|test|check|product-check|ci-check|ci-qtest|ci-qtest-core|ci-qtest-full-tcg|ci-miri|ci-miri-fast|ci-miri-full|ci-supply-chain|ci-docs|ci-fuzz-smoke|ci-bench|ci-bench-schema|ci-release-dry-run|ci-container|ci-doctor|doctor|iso|run|qtest|phase-gate|bisect-case|bisect-plan|abi-check|loom|disk|mkdisk|bench|crash-loop|symbolize|gen-syscall-docs|gen-utility-docs|docs|linkcheck|brand-check|release>"
            );
            Err("unknown or missing subcommand".to_string())
        }
    }
}

/// `build [--release] [--features a,b]` — build the kernel ELF.
fn build(args: &[String]) -> Result<(), String> {
    let release = args.iter().any(|a| a == "--release");
    let features = parse_features(args)?;
    step("build kernel");
    kernel(
        "build",
        if release { &["--release"] } else { &[] },
        &features,
    )
}

/// Parse an optional `--features a,b` flag into a borrowed string list.
fn parse_features(args: &[String]) -> Result<Vec<&str>, String> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--features" {
            let value = args
                .get(index + 1)
                .ok_or("--features requires a comma-separated argument")?;
            let features: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if features.is_empty() {
                return Err("--features requires at least one feature".to_string());
            }
            return Ok(features);
        }
        index += 1;
    }
    Ok(Vec::new())
}

/// `fmt` — format the whole workspace in place.
fn fmt() -> Result<(), String> {
    step("fmt");
    cargo(&["fmt", "--all"])
}

/// `clippy` — lint host crates and the kernel.
fn clippy() -> Result<(), String> {
    step("clippy (host)");
    cargo(&["clippy", "--all-targets", "--", "-D", "warnings"])?;
    step("clippy (xtask)");
    cargo(&[
        "clippy",
        "-p",
        "xtask",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ])?;
    step("clippy (kernel)");
    kernel("clippy", &["--", "-D", "warnings"], &[])
}

/// `test` — run host unit tests (workspace default members).
fn test() -> Result<(), String> {
    step("test (host)");
    cargo(&["test"])
}

/// `check` — formatting, clippy, host tests, loom models, and a kernel build.
fn check() -> Result<(), String> {
    step("fmt --check");
    cargo(&["fmt", "--all", "--", "--check"])?;
    step("clippy (host)");
    cargo(&["clippy", "--all-targets", "--", "-D", "warnings"])?;
    step("clippy (xtask)");
    cargo(&[
        "clippy",
        "-p",
        "xtask",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ])?;
    step("clippy (kernel)");
    kernel("clippy", &["--", "-D", "warnings"], &[])?;
    step("clippy (kernel, lockdep)");
    kernel("clippy", &["--", "-D", "warnings"], &["lockdep"])?;
    step("test (host)");
    cargo(&["test"])?;
    loom()?;
    audit_unsafe()?;
    brand_check()?;
    step("build (kernel)");
    kernel("build", &[], &[])?;
    product_check()?;
    Ok(())
}

/// `product-check` — prove a no-feature product build contains no test code.
///
/// Both debug and release artifacts are built into an isolated Cargo target
/// directory so stale test binaries cannot hide a leak. The check rejects the
/// `QTEST:` marker literal, qtest/self-test symbols, boot checkpoints, and any
/// feature graph that enables `selftest`, `qtest-*`, `checkpoints`, or
/// `lockdep`.
fn product_check() -> Result<(), String> {
    step("product-check: isolated product build");
    let base = root().join("target/product-check");
    if base.exists() {
        fs::remove_dir_all(&base).map_err(|e| format!("remove product-check dir: {e}"))?;
    }
    fs::create_dir_all(&base).map_err(|e| format!("create product-check dir: {e}"))?;

    for (label, extra) in [("debug", &[][..]), ("release", &["--release"][..])] {
        println!("product-check: kernel ({label})");
        kernel_in(Some(&base), "build", extra, &[])?;
        println!("product-check: userland ({label})");
        userland_package_in(Some(&base), "centaur-init", "build", extra, &[])?;
        userland_package_in(Some(&base), "centaur-utils", "build", extra, &[])?;
    }

    let forbidden = [
        "QTEST:",
        "qtest",
        "selftest",
        "isa_debug_exit",
        "BOOTSTEP",
        "BENCH:",
    ];
    let mut artifacts = Vec::new();
    for profile in ["debug", "release"] {
        artifacts.push(
            base.join(format!("x86_64-centaur-kernel/{profile}"))
                .join(KERNEL_BIN),
        );
        artifacts.push(
            base.join(format!("x86_64-centaur-user/{profile}"))
                .join(INIT_BIN),
        );
        for binary in PRODUCT_BINS {
            artifacts.push(
                base.join(format!("x86_64-centaur-user/{profile}"))
                    .join(binary),
            );
        }
    }

    let mut scanned = 0usize;
    for path in &artifacts {
        if !path.is_file() {
            return Err(format!(
                "product-check: missing product artifact {}",
                path.display()
            ));
        }
        let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        for token in forbidden {
            if contains_bytes(&bytes, token.as_bytes()) {
                return Err(format!(
                    "product-check: {} contains forbidden test token `{token}`",
                    path.display()
                ));
            }
        }
        scanned += 1;
    }

    // Build-time ABI consistency: both sides must have been compiled against
    // the same `centaur-abi` revision. The tag is emitted into a kept section
    // by the crate itself, so this also catches a stale userland object.
    step("product-check: ABI tag");
    for profile in ["debug", "release"] {
        for (label, path) in [
            (
                "kernel",
                base.join(format!("x86_64-centaur-kernel/{profile}"))
                    .join(KERNEL_BIN),
            ),
            (
                "userland",
                base.join(format!("x86_64-centaur-user/{profile}"))
                    .join(INIT_BIN),
            ),
        ] {
            let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            if !contains_bytes(&bytes, &centaur_abi::CENTAUR_ABI_TAG) {
                return Err(format!(
                    "product-check: {label} {profile} artifact {} is missing the ABI tag for version {}",
                    path.display(),
                    centaur_abi::ABI_VERSION
                ));
            }
        }
    }
    println!(
        "product-check: ABI tag {} present in kernel and userland",
        core::str::from_utf8(&centaur_abi::CENTAUR_ABI_TAG)
            .unwrap_or("centaur-abi")
            .trim_end_matches('\0')
    );

    step("product-check: feature graph");
    for package in ["chiron", "centaur-init", "centaur-utils"] {
        let output = Command::new("cargo")
            .args(["tree", "-p", package, "-e", "features"])
            .current_dir(root())
            .output()
            .map_err(|e| format!("cargo tree -p {package}: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "product-check: cargo tree failed for {package}:
{}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let graph = String::from_utf8_lossy(&output.stdout);
        for token in [
            "feature \"selftest\"",
            "feature \"qtest",
            "feature \"checkpoints\"",
            "feature \"lockdep\"",
        ] {
            if graph.contains(token) {
                return Err(format!(
                    "product-check: {package} feature graph enables `{token}`"
                ));
            }
        }
    }

    println!("product-check: OK ({scanned} artifacts, no forbidden test tokens, no test features)");
    Ok(())
}

/// `abi-check` — prove the kernel and userland ELFs carry the same ABI tag.
///
/// `check` already covers this through `product-check`; this subcommand is the
/// focused entry point for CI and for a quick after-edit sanity check.
fn abi_check() -> Result<(), String> {
    step("abi-check: build kernel");
    kernel("build", &[], &[])?;
    step("abi-check: build userland");
    userland_package_in(None, "centaur-init", "build", &[], &["selftest"])?;
    let kernel_elf = root()
        .join("target/x86_64-centaur-kernel/debug")
        .join(KERNEL_BIN);
    let init_elf = root()
        .join("target/x86_64-centaur-user/debug")
        .join(INIT_BIN);
    for (label, path) in [("kernel", &kernel_elf), ("userland", &init_elf)] {
        let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        if !contains_bytes(&bytes, &centaur_abi::CENTAUR_ABI_TAG) {
            return Err(format!(
                "abi-check: {label} {} is missing the ABI tag for version {}; rebuild both sides",
                path.display(),
                centaur_abi::ABI_VERSION
            ));
        }
    }
    println!(
        "abi-check: kernel and userland both carry centaur-abi version {}",
        centaur_abi::ABI_VERSION
    );
    Ok(())
}

/// `phase-gate` — `check` plus the full KVM `-smp 4` qtest sweep.
///
/// Writes `target/phase-gate.json` with one record per case. An expected-fail
/// case (see `tests/expected-fail.txt`) counts as a known red, but the gate
/// fails if it unexpectedly passes.
fn phase_gate(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err("phase-gate takes no arguments".to_string());
    }
    if !kvm_usable() {
        return Err("phase-gate: /dev/kvm is not usable; the gate requires KVM".to_string());
    }
    if let Ok(mut guard) = QTEST_ACCEL.lock() {
        *guard = Some(Accel::Kvm);
    }
    if let Ok(mut guard) = QTEST_CPU.lock() {
        *guard = None;
    }
    QTEST_SMP.store(4, Ordering::Relaxed);
    QTEST_SMP_GIVEN.store(true, Ordering::Relaxed);
    if let Ok(mut guard) = CASE_RECORDS.lock() {
        guard.clear();
    }

    let check_result = check();
    let qtest_result = run_cases("all", 1);
    write_phase_gate_report()?;
    match (check_result, qtest_result) {
        (Ok(()), Ok(())) => {
            println!("phase-gate: PASS (KVM, -smp 4, report target/phase-gate.json)");
            Ok(())
        }
        (Err(check), Ok(())) => Err(format!("phase-gate: check failed: {check}")),
        (Ok(()), Err(qtest)) => Err(format!("phase-gate: qtest failed: {qtest}")),
        (Err(check), Err(qtest)) => Err(format!(
            "phase-gate: check failed: {check}\nphase-gate: qtest failed: {qtest}"
        )),
    }
}

/// Write `target/phase-gate.json` from the recorded qtest cases.
fn write_phase_gate_report() -> Result<(), String> {
    let records = CASE_RECORDS
        .lock()
        .map_err(|_| "phase-gate: case records lock poisoned".to_string())?
        .clone();
    let expected = expected_failures();
    let mut out = String::from("{\n  \"accelerator\": \"KVM\",\n  \"smp\": 4,\n  \"cases\": [\n");
    for (index, record) in records.iter().enumerate() {
        let result = if record.passed {
            "pass"
        } else if expected.contains_key(&record.case) {
            "expected-fail"
        } else {
            "fail"
        };
        out.push_str(&format!(
            "    {{\"case\": {}, \"accelerator\": {}, \"cpu\": {}, \"smp\": {}, \"result\": {}, \"duration_ms\": {}}}{}\n",
            json_string(&record.case),
            json_string(&record.accelerator),
            json_string(&record.cpu),
            record.smp,
            json_string(result),
            record.duration_ms,
            if index + 1 == records.len() { "" } else { "," }
        ));
    }
    out.push_str("  ]\n}\n");
    let path = root().join("target/phase-gate.json");
    fs::write(&path, out).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

/// `ci-check` — the local equivalent of the CI correctness job.
fn ci_check() -> Result<(), String> {
    check()?;
    step("syscall docs check");
    gen_syscall_docs(&["--check".to_string()])?;
    step("utility docs check");
    gen_utility_docs(&["--check".to_string()])
}

/// `ci-qtest` — boot every default qtest case, exactly as CI does.
fn ci_qtest() -> Result<(), String> {
    qtest(&["--case".to_string(), "all".to_string()])
}

/// One case in `tests/ci-core.txt`.
struct CiCase {
    name: String,
    smp: u32,
    timeout_secs: u64,
}

/// `ci-qtest-core` — the small TCG sweep that fits a hosted runner.
///
/// The list lives in `tests/ci-core.txt` so a developer can run exactly the
/// same cases locally. Each case carries its own vCPU count and timeout; the
/// timeout caps the per-QEMU deadline inside the case implementation.
fn ci_qtest_core() -> Result<(), String> {
    let cases = read_ci_core_cases()?;
    if let Ok(mut guard) = QTEST_ACCEL.lock() {
        *guard = Some(Accel::Tcg);
    }
    let expected = expected_failures();
    let mut failures = Vec::new();
    for case in &cases {
        QTEST_SMP.store(case.smp, Ordering::Relaxed);
        QTEST_SMP_GIVEN.store(true, Ordering::Relaxed);
        QTEST_TIMEOUT_CAP.store(case.timeout_secs, Ordering::Relaxed);
        let result = run_case_recorded(&case.name, 1);
        match (result, expected.get(&case.name)) {
            (Ok(()), Some(entry)) => failures.push(format!(
                "case={}: unexpectedly passed; remove it from tests/expected-fail.txt (was expected to fail in {})",
                case.name, entry.phase
            )),
            (Ok(()), None) => {}
            (Err(_), Some(entry)) => {
                println!(
                    "qtest case '{}' failed as expected ({}, -smp {}): {}",
                    case.name, entry.phase, case.smp, entry.reason
                );
            }
            (Err(error), None) => failures.push(format!("case={}: {error}", case.name)),
        }
    }
    QTEST_TIMEOUT_CAP.store(0, Ordering::Relaxed);
    let report = write_qtest_reports();
    let outcome = if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "qtest-core had {} failure(s):\n{}",
            failures.len(),
            failures.join("\n")
        ))
    };
    match (outcome, report) {
        (Err(outcome), Err(report)) => Err(format!("{outcome}\n{report}")),
        (Err(outcome), Ok(())) => Err(outcome),
        (Ok(()), Err(report)) => Err(report),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Read and validate `tests/ci-core.txt`.
///
/// Format: `<case> [smp=N] [timeout=SECONDS]`, `#` starts a comment.
fn read_ci_core_cases() -> Result<Vec<CiCase>, String> {
    const MAX_CASES: usize = 14;
    let path = root().join("tests/ci-core.txt");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut cases = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let name = fields
            .next()
            .ok_or_else(|| format!("{}:{}: missing case name", path.display(), index + 1))?
            .to_string();
        let mut smp = 1u32;
        let mut timeout_secs = 240u64;
        for field in fields {
            if let Some(value) = field.strip_prefix("smp=") {
                smp = value.parse().map_err(|_| {
                    format!("{}:{}: invalid smp=`{value}`", path.display(), index + 1)
                })?;
            } else if let Some(value) = field.strip_prefix("timeout=") {
                timeout_secs = value.parse().map_err(|_| {
                    format!(
                        "{}:{}: invalid timeout=`{value}`",
                        path.display(),
                        index + 1
                    )
                })?;
            } else {
                return Err(format!(
                    "{}:{}: unknown field `{field}`",
                    path.display(),
                    index + 1
                ));
            }
        }
        if smp == 0 || timeout_secs == 0 {
            return Err(format!(
                "{}:{}: smp and timeout must be positive",
                path.display(),
                index + 1
            ));
        }
        if case_function(&name).is_none() {
            return Err(format!(
                "{}:{}: unknown qtest case `{name}`",
                path.display(),
                index + 1
            ));
        }
        cases.push(CiCase {
            name,
            smp,
            timeout_secs,
        });
    }
    if cases.is_empty() {
        return Err(format!("{} lists no cases", path.display()));
    }
    if cases.len() > MAX_CASES {
        return Err(format!(
            "{} lists {} cases; the hosted-runner budget is at most {MAX_CASES}",
            path.display(),
            cases.len()
        ));
    }
    Ok(cases)
}

/// `ci-qtest-full-tcg` — the nightly full sweep on TCG (no KVM required).
fn ci_qtest_full_tcg() -> Result<(), String> {
    qtest(&[
        "--accel".to_string(),
        "tcg".to_string(),
        "--case".to_string(),
        "all".to_string(),
    ])
}

/// `ci-miri` — run Miri over every host-testable crate.
fn ci_miri() -> Result<(), String> {
    ci_miri_full()
}

/// Crates with unsafe code that Miri must see on every push.
const MIRI_FAST_CRATES: &[&str] = &[
    "centaur-abi",
    "centaur-cap",
    "centaur-fs",
    "centaur-lock",
    "centaur-mm",
    "centaur-ring",
    "centaur-sched",
    "centaur-vfs",
];

/// `ci-miri-fast` — the 15-minute Miri budget over unsafe-bearing crates.
fn ci_miri_fast() -> Result<(), String> {
    run_miri(MIRI_FAST_CRATES, 8)
}

/// `ci-miri-full` — the weekly long-form Miri run over every host crate.
fn ci_miri_full() -> Result<(), String> {
    const CRATES: &[&str] = &[
        "centaur-abi",
        "centaur-acpi",
        "centaur-alloc",
        "centaur-async",
        "centaur-block",
        "centaur-cap",
        "centaur-cpu",
        "centaur-elf",
        "centaur-font",
        "centaur-fs",
        "centaur-gfx",
        "centaur-input",
        "centaur-ipc",
        "centaur-log",
        "centaur-manifest",
        "centaur-mm",
        "centaur-net",
        "centaur-nvme",
        "centaur-pci",
        "centaur-rand",
        "centaur-ring",
        "centaur-sched",
        "centaur-sec",
        "centaur-shell-core",
        "centaur-term",
        "centaur-time",
        "centaur-trace",
    ];
    run_miri(CRATES, 32)
}

/// Run `cargo miri test` for each crate with the requested property budget.
fn run_miri(crates: &[&str], proptest_cases: u32) -> Result<(), String> {
    for krate in crates {
        step(&format!("miri: {krate} (PROPTEST_CASES={proptest_cases})"));
        let status = Command::new("cargo")
            .args(["miri", "test", "-p", krate])
            .current_dir(root())
            // The async test reactor uses a mock integer address; the
            // production crates use real provenance.
            .env("MIRIFLAGS", "-Zmiri-disable-isolation")
            .env("PROPTEST_CASES", proptest_cases.to_string())
            .status()
            .map_err(|e| format!("run miri for {krate}: {e}"))?;
        if !status.success() {
            return Err(format!("miri failed for {krate}: {status}"));
        }
    }
    Ok(())
}

/// `ci-supply-chain` — dependency policy and advisory audit.
fn ci_supply_chain() -> Result<(), String> {
    step("cargo deny");
    cargo(&["deny", "--locked", "check"])?;
    step("cargo audit");
    cargo(&["audit"])
}

/// `ci-docs` — syscall reference, spelling, book, rustdoc, and link check.
fn ci_docs() -> Result<(), String> {
    // The hosted job sets this, but the container and a local run must behave
    // the same way: a broken intra-doc link is an error.
    let existing = env::var("RUSTDOCFLAGS").unwrap_or_default();
    if !existing.contains("-D warnings") {
        env::set_var("RUSTDOCFLAGS", format!("{existing} -D warnings").trim());
    }
    step("syscall docs check");
    gen_syscall_docs(&["--check".to_string()])?;
    step("typos");
    run("typos", &[])?;
    docs(&[])?;
    linkcheck()
}

/// `ci-doctor --job NAME` — the CI wrapper around `doctor`.
///
/// It runs `doctor` in a child process so the full report can be uploaded as
/// an artifact even when a required tool is missing.
fn ci_doctor(args: &[String]) -> Result<(), String> {
    let job = args
        .iter()
        .position(|arg| arg == "--job")
        .and_then(|index| args.get(index + 1))
        .cloned()
        .unwrap_or_else(|| "boot".to_string());
    let target = root().join("target");
    fs::create_dir_all(&target).map_err(|e| format!("create target dir: {e}"))?;
    let report = target.join(format!("doctor-{job}.txt"));

    let executable = env::current_exe().map_err(|e| format!("locate xtask binary: {e}"))?;
    let output = Command::new(&executable)
        .arg("doctor")
        .args(args)
        .current_dir(root())
        .output()
        .map_err(|e| format!("run doctor: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    print!("{stdout}");
    eprint!("{stderr}");
    let text = format!("{stdout}{stderr}");
    fs::write(&report, &text).map_err(|e| format!("write {}: {e}", report.display()))?;
    println!("doctor report: {}", report.display());
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("doctor failed for job `{job}`"))
    }
}

/// `doctor [--job NAME]` — report the host toolchain and boot prerequisites.
///
/// Every CI job runs this before its real command and uploads the output. The
/// exit status is non-zero only when a tool required by `--job` is missing or
/// unusable; `--job` defaults to `boot`, which requires the full QEMU,
/// firmware, ISO, and Limine stack.
fn doctor(args: &[String]) -> Result<(), String> {
    let mut job = "boot".to_string();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--job" => {
                job = args
                    .get(index + 1)
                    .cloned()
                    .ok_or("--job requires a job name")?;
                index += 1;
            }
            other => return Err(format!("unknown `doctor` flag: {other}")),
        }
        index += 1;
    }
    let required = doctor_requirements(&job)?;

    println!("CentaurOS doctor");
    println!("  job: {job}");
    println!("  os: {}", os_description());
    println!("  cwd: {}", root().display());

    let (qemu_ok, qemu_version) = tool_status("qemu-system-x86_64", &["--version"]);
    print_status("qemu", qemu_ok, &qemu_version, required.contains(&"qemu"));
    if qemu_ok {
        println!("  accelerators:");
        for line in qemu_accelerators() {
            println!("    {line}");
        }
        println!(
            "  /dev/kvm: {}",
            if kvm_usable() {
                "usable (read/write)"
            } else if Path::new("/dev/kvm").exists() {
                "present but not usable by this user (TCG will be used)"
            } else {
                "absent (TCG will be used)"
            }
        );
    }

    let discovery = firmware::discover();
    let firmware_ok = discovery.firmware.is_some();
    if let Some(firmware) = &discovery.firmware {
        println!(
            "  firmware: {} + {} ({}; formats {} / {})",
            firmware.code.display(),
            firmware.vars.display(),
            discovery.origin,
            firmware.code_format,
            firmware.vars_format
        );
    } else {
        println!("  firmware: NONE");
    }
    for candidate in &discovery.candidates {
        let status = if candidate.accepted.is_some() {
            "accepted"
        } else {
            "rejected"
        };
        println!("    {status}: {} — {}", candidate.label, candidate.detail);
    }
    print_status(
        "firmware",
        firmware_ok,
        if firmware_ok {
            "bootable UEFI pair selected"
        } else {
            "no bootable UEFI pair (see rejected candidates above)"
        },
        required.contains(&"firmware"),
    );

    let (xorriso_ok, xorriso_version) = tool_status("xorriso", &["-version"]);
    print_status(
        "xorriso",
        xorriso_ok,
        &xorriso_version,
        required.contains(&"xorriso"),
    );
    let (mtools_ok, mtools_version) = tool_status("mformat", &["-V"]);
    print_status(
        "mtools",
        mtools_ok,
        &mtools_version,
        required.contains(&"mtools"),
    );
    let limine_path = limine_dir().join("limine");
    let limine_program = if limine_path.is_file() {
        limine_path.to_str().unwrap_or("limine")
    } else {
        "limine"
    };
    let (limine_ok, limine_version) = tool_status(limine_program, &["--version"]);
    print_status(
        "limine",
        limine_ok,
        &limine_version,
        required.contains(&"limine"),
    );

    let (mdbook_ok, mdbook_version) = tool_status("mdbook", &["--version"]);
    print_status(
        "mdbook",
        mdbook_ok,
        &mdbook_version,
        required.contains(&"mdbook"),
    );
    let (mermaid_ok, mermaid_version) = tool_status("mdbook-mermaid", &["--version"]);
    print_status(
        "mdbook-mermaid",
        mermaid_ok,
        &mermaid_version,
        required.contains(&"mdbook-mermaid"),
    );
    let (typos_ok, typos_version) = tool_status("typos", &["--version"]);
    print_status(
        "typos",
        typos_ok,
        &typos_version,
        required.contains(&"typos"),
    );
    let (deny_ok, deny_version) = tool_status("cargo", &["deny", "--version"]);
    print_status(
        "cargo-deny",
        deny_ok,
        &deny_version,
        required.contains(&"cargo-deny"),
    );
    let (audit_ok, audit_version) = tool_status("cargo", &["audit", "--version"]);
    print_status(
        "cargo-audit",
        audit_ok,
        &audit_version,
        required.contains(&"cargo-audit"),
    );
    let (miri_ok, miri_version) = tool_status("cargo", &["miri", "--version"]);
    print_status(
        "cargo-miri",
        miri_ok,
        &miri_version,
        required.contains(&"miri"),
    );
    let (fuzz_ok, fuzz_version) = tool_status("cargo", &["fuzz", "--version"]);
    print_status(
        "cargo-fuzz",
        fuzz_ok,
        &fuzz_version,
        required.contains(&"cargo-fuzz"),
    );
    let engine = container_engine();
    print_status(
        "container engine",
        engine.is_some(),
        &engine
            .clone()
            .map(|(name, version)| format!("{name}: {version}"))
            .unwrap_or_else(|| "neither podman nor docker was found".to_string()),
        required.contains(&"container"),
    );

    let disk = free_disk();
    println!("  free disk: {disk}");

    let mut missing = Vec::new();
    if required.contains(&"qemu") && !qemu_ok {
        missing.push("qemu");
    }
    if required.contains(&"firmware") && !firmware_ok {
        missing.push("firmware");
    }
    if required.contains(&"xorriso") && !xorriso_ok {
        missing.push("xorriso");
    }
    if required.contains(&"mtools") && !mtools_ok {
        missing.push("mtools");
    }
    if required.contains(&"limine") && !limine_ok {
        missing.push("limine");
    }
    if required.contains(&"mdbook") && !mdbook_ok {
        missing.push("mdbook");
    }
    if required.contains(&"mdbook-mermaid") && !mermaid_ok {
        missing.push("mdbook-mermaid");
    }
    if required.contains(&"typos") && !typos_ok {
        missing.push("typos");
    }
    if required.contains(&"cargo-deny") && !deny_ok {
        missing.push("cargo-deny");
    }
    if required.contains(&"cargo-audit") && !audit_ok {
        missing.push("cargo-audit");
    }
    if required.contains(&"miri") && !miri_ok {
        missing.push("cargo-miri");
    }
    if required.contains(&"cargo-fuzz") && !fuzz_ok {
        missing.push("cargo-fuzz");
    }
    if required.contains(&"container") && engine.is_none() {
        missing.push("container engine");
    }

    if missing.is_empty() {
        println!("doctor: OK (all tools required by job `{job}` are present)");
        Ok(())
    } else {
        Err(format!(
            "doctor: missing required tool(s) for job `{job}`: {}",
            missing.join(", ")
        ))
    }
}

/// Tools each CI job needs.
fn doctor_requirements(job: &str) -> Result<Vec<&'static str>, String> {
    Ok(match job {
        "check" => vec![],
        "boot" | "qtest" | "qtest-core" | "qtest-full-tcg" | "bench" | "release" => {
            vec!["qemu", "firmware", "xorriso", "mtools", "limine"]
        }
        "docs" => vec!["mdbook", "mdbook-mermaid", "typos"],
        "supply-chain" => vec!["cargo-deny", "cargo-audit"],
        "miri-fast" | "miri-full" => vec!["miri"],
        "fuzz-smoke" => vec!["cargo-fuzz"],
        "container" => vec!["container"],
        other => {
            return Err(format!(
                "unknown doctor job `{other}` (expected check, boot, qtest-core, \
                 qtest-full-tcg, docs, supply-chain, miri-fast, miri-full, \
                 fuzz-smoke, bench, release, or container)"
            ))
        }
    })
}

/// Print one `[ok]`/`[missing]` tool line.
fn print_status(name: &str, ok: bool, detail: &str, required: bool) {
    let marker = if ok { "ok" } else { "missing" };
    let suffix = if required { "required" } else { "optional" };
    println!("  [{marker}] {name} ({suffix}): {detail}");
}

/// Run a tool with version arguments and return whether it worked plus a
/// one-line description.
fn tool_status(program: &str, args: &[&str]) -> (bool, String) {
    match Command::new(program).args(args).output() {
        Ok(output) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            if text.trim().is_empty() {
                text = String::from_utf8_lossy(&output.stderr).into_owned();
            }
            let line = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("no version output")
                .to_string();
            (output.status.success(), line)
        }
        Err(error) => (false, format!("not found: {error}")),
    }
}

/// List the accelerators this QEMU binary was built with.
fn qemu_accelerators() -> Vec<String> {
    let output = Command::new("qemu-system-x86_64")
        .args(["-accel", "help"])
        .output();
    let Ok(output) = output else {
        return vec!["could not run qemu-system-x86_64 -accel help".to_string()];
    };
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.ends_with(':'))
        .map(str::to_string)
        .collect()
}

/// A one-line OS description from `/etc/os-release`.
fn os_description() -> String {
    let Ok(text) = fs::read_to_string("/etc/os-release") else {
        return "unknown".to_string();
    };
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .map(|value| value.trim_matches('"').to_string())
    };
    match (field("NAME"), field("VERSION_ID")) {
        (Some(name), Some(version)) => format!("{name} {version}"),
        (Some(name), None) => name,
        _ => "unknown".to_string(),
    }
}

/// Available space on the filesystem holding the workspace.
fn free_disk() -> String {
    let output = Command::new("df")
        .args(["-h", "."])
        .current_dir(root())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let line = text.lines().nth(1).unwrap_or("").trim().to_string();
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 4 {
                format!("{} available on {}", fields[3], fields[5])
            } else {
                line
            }
        }
        _ => "could not run df".to_string(),
    }
}

/// The container engine to use, preferring podman.
fn container_engine() -> Option<(&'static str, String)> {
    for name in ["podman", "docker"] {
        let (ok, version) = tool_status(name, &["--version"]);
        if ok {
            return Some((name, version));
        }
    }
    None
}

/// `ci-fuzz-smoke [--seconds N]` — short fuzz run for every target.
fn ci_fuzz_smoke(args: &[String]) -> Result<(), String> {
    let mut seconds = 30u64;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--seconds" {
            seconds = args
                .get(index + 1)
                .and_then(|value| value.parse().ok())
                .filter(|value: &u64| *value > 0)
                .ok_or("--seconds requires a positive integer")?;
            index += 1;
        }
        index += 1;
    }
    const TARGETS: &[&str] = &[
        "elf_parse",
        "manifest_parse",
        "cfs_mount",
        "net_parse",
        "tcp_segment",
        "shell_parse",
        "ring_sqe",
        "value_wire",
        "regex_parse",
    ];
    let fuzz = root().join("fuzz");
    for target in TARGETS {
        step(&format!("fuzz smoke: {target} ({seconds}s)"));
        let status = Command::new("cargo")
            .args([
                "fuzz",
                "run",
                target,
                "--",
                &format!("-max_total_time={seconds}"),
                "-rss_limit_mb=2048",
                "-print_final_stats=1",
            ])
            .current_dir(&fuzz)
            .status()
            .map_err(|e| format!("run fuzz target {target}: {e}"))?;
        if !status.success() {
            return Err(format!("fuzz target {target} failed: {status}"));
        }
    }
    Ok(())
}

/// `ci-bench [--runs N]` — the benchmark suite used by the CI trend job.
fn ci_bench(args: &[String]) -> Result<(), String> {
    let mut bench_args = vec!["--runs".to_string(), "1".to_string()];
    bench_args.extend_from_slice(args);
    bench(&bench_args)
}

/// `ci-bench-schema` — check the benchmark generators against their fixture.
///
/// Benchmark numbers need KVM and are measured locally; the schema check makes
/// sure the JSON and Markdown the local run writes are still what consumers
/// expect.
fn ci_bench_schema() -> Result<(), String> {
    step("benchmark schema");
    cargo(&["test", "-p", "xtask", "bench_schema", "--", "--nocapture"])
}

/// `ci-container <job>` — run one CI command inside the parity image.
///
/// The repository is mounted read-write and `target/` lives in a named volume.
/// `/dev/kvm` is deliberately not passed through: the point is to reproduce a
/// hosted runner, which only has TCG.
fn ci_container(args: &[String]) -> Result<(), String> {
    let job = args
        .first()
        .ok_or("usage: cargo xtask ci-container <job>")?
        .clone();
    const JOBS: &[&str] = &[
        "check",
        "qtest-core",
        "qtest-full-tcg",
        "docs",
        "supply-chain",
        "miri-fast",
        "miri-full",
        "fuzz-smoke",
        "bench-schema",
        "linkcheck-external",
    ];
    if !JOBS.contains(&job.as_str()) {
        return Err(format!(
            "ci-container: unknown job `{job}` (expected {})",
            JOBS.join(", ")
        ));
    }
    if args.len() > 1 {
        return Err(format!("ci-container: unexpected argument `{}`", args[1]));
    }

    let (engine, _) =
        container_engine().ok_or("ci-container: neither podman nor docker is installed")?;
    let tag = "centaur-ci:local";
    let dockerfile = root().join("ci/Dockerfile");
    if !dockerfile.is_file() {
        return Err(format!("ci-container: {} is missing", dockerfile.display()));
    }

    step(&format!("container build ({engine})"));
    let status = Command::new(engine)
        .args([
            "build",
            "-t",
            tag,
            "-f",
            dockerfile.to_str().unwrap_or("ci/Dockerfile"),
        ])
        .arg(root())
        .status()
        .map_err(|e| format!("run {engine} build: {e}"))?;
    if !status.success() {
        return Err(format!("ci-container: {engine} build failed: {status}"));
    }

    let uid = command_output("id", &["-u"]).unwrap_or_else(|| "1000".to_string());
    let gid = command_output("id", &["-g"]).unwrap_or_else(|| "1000".to_string());
    let mut run = Command::new(engine);
    run.arg("run")
        .arg("--rm")
        .arg("-v")
        .arg(format!("{}:/workspace", root().display()))
        .arg("-v")
        .arg("centaur-ci-target:/workspace/target")
        .arg("-w")
        .arg("/workspace")
        .arg("-e")
        .arg("CARGO_TERM_COLOR=always")
        .arg("-e")
        .arg("HOME=/tmp/home");
    if engine == "podman" {
        // Rootless podman maps the container user to the invoking host user,
        // so files written into the bind mount stay owned by the developer.
        run.arg("--userns=keep-id");
    } else {
        run.arg("--user").arg(format!("{uid}:{gid}"));
    }
    run.arg(tag)
        .arg("cargo")
        .arg("xtask")
        .arg(format!("ci-{job}"))
        .current_dir(root());

    step(&format!("container run: ci-{job} ({engine})"));
    let status = run
        .status()
        .map_err(|e| format!("run {engine} for ci-{job}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "ci-container: ci-{job} failed inside {engine}: {status}"
        ))
    }
}

/// The first non-empty line of a command's stdout.
fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// `ci-release-dry-run [version]` — build and boot-test the release ISO
/// without publishing it.
fn ci_release_dry_run(args: &[String]) -> Result<(), String> {
    let requested = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .cloned()
        .or_else(|| env::var("CENTAUR_VERSION").ok())
        .filter(|version| version != "0.0.0");
    let version = match requested {
        Some(version) => version,
        // A manual dry run with no explicit version uses the newest released
        // CHANGELOG section, so the release-notes step has real input.
        None => latest_changelog_version()
            .ok_or("ci-release-dry-run: no version given and CHANGELOG has no X.Y.Z section")?,
    };
    release(&[version, "--dry-run".to_string(), "--no-clean".to_string()])
}

/// The newest `## [X.Y.Z]` version in `CHANGELOG.md`.
fn latest_changelog_version() -> Option<String> {
    let text = fs::read_to_string(root().join("CHANGELOG.md")).ok()?;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("## [") else {
            continue;
        };
        let Some(version) = rest.split(']').next() else {
            continue;
        };
        if version.split('.').count() == 3
            && version
                .split('.')
                .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        {
            return Some(version.to_string());
        }
    }
    None
}

/// What `brand-check` verifies about one file in `assets/brand/`.
#[derive(Clone, Copy)]
enum BrandCheck {
    /// Well-formed XML with an `<svg>` root.
    Svg,
    /// PNG whose IHDR reports these exact pixel dimensions.
    Png(u32, u32),
    /// Raw row-major 8-bit alpha mask of these dimensions.
    Alpha(u32, u32),
    /// ICO container; the magic and image count are checked.
    Ico,
}

/// One file in the brand kit and the invariant it must satisfy.
struct BrandAsset {
    path: &'static str,
    check: BrandCheck,
}

/// The shipped brand kit. The alpha masks and preview images are intentionally
/// separate files: the kernel consumes the raw masks, while the previews are
/// for humans.
const BRAND_ASSETS: &[BrandAsset] = &[
    BrandAsset {
        path: "assets/brand/logo-light.svg",
        check: BrandCheck::Svg,
    },
    BrandAsset {
        path: "assets/brand/logo-dark.svg",
        check: BrandCheck::Svg,
    },
    BrandAsset {
        path: "assets/brand/logo-icon.svg",
        check: BrandCheck::Svg,
    },
    BrandAsset {
        path: "assets/brand/logo-bold-light.svg",
        check: BrandCheck::Svg,
    },
    BrandAsset {
        path: "assets/brand/favicon.svg",
        check: BrandCheck::Svg,
    },
    BrandAsset {
        path: "assets/brand/favicon.ico",
        check: BrandCheck::Ico,
    },
    BrandAsset {
        path: "assets/brand/icon-16.png",
        check: BrandCheck::Png(16, 16),
    },
    BrandAsset {
        path: "assets/brand/icon-32.png",
        check: BrandCheck::Png(32, 32),
    },
    BrandAsset {
        path: "assets/brand/icon-48.png",
        check: BrandCheck::Png(48, 48),
    },
    BrandAsset {
        path: "assets/brand/icon-180.png",
        check: BrandCheck::Png(180, 180),
    },
    BrandAsset {
        path: "assets/brand/icon-192.png",
        check: BrandCheck::Png(192, 192),
    },
    BrandAsset {
        path: "assets/brand/icon-512.png",
        check: BrandCheck::Png(512, 512),
    },
    BrandAsset {
        path: "assets/brand/logo-light-1024.png",
        check: BrandCheck::Png(1024, 1024),
    },
    BrandAsset {
        path: "assets/brand/logo-dark-1024.png",
        check: BrandCheck::Png(1024, 1024),
    },
    BrandAsset {
        path: "assets/brand/social-preview-1280x640.png",
        check: BrandCheck::Png(1280, 640),
    },
    BrandAsset {
        path: "assets/brand/boot-logo-320.alpha",
        check: BrandCheck::Alpha(320, 320),
    },
    BrandAsset {
        path: "assets/brand/boot-logo-320-preview.png",
        check: BrandCheck::Png(320, 320),
    },
    BrandAsset {
        path: "assets/brand/boot-logo-192.alpha",
        check: BrandCheck::Alpha(192, 192),
    },
    BrandAsset {
        path: "assets/brand/boot-logo-192-preview.png",
        check: BrandCheck::Png(192, 192),
    },
];

/// The retired brand names, one per line. Kept in a data file so the checker's
/// source contains no retired path and can be scanned like every other file.
const RETIRED_ASSETS: &str = include_str!("../retired-assets.txt");

/// Brand files copied into the book. They must stay byte-identical to the
/// source assets, because the docs are not allowed to drift from the kit.
const BRAND_MIRRORS: &[(&str, &str)] = &[
    ("docs/theme/favicon.svg", "assets/brand/favicon.svg"),
    ("docs/theme/favicon.png", "assets/brand/icon-32.png"),
    (
        "docs/src/brand/logo-light.svg",
        "assets/brand/logo-light.svg",
    ),
    ("docs/src/brand/logo-dark.svg", "assets/brand/logo-dark.svg"),
    ("docs/src/brand/logo-icon.svg", "assets/brand/logo-icon.svg"),
    ("docs/src/brand/favicon.svg", "assets/brand/favicon.svg"),
    ("docs/src/brand/favicon.ico", "assets/brand/favicon.ico"),
    ("docs/src/brand/icon-180.png", "assets/brand/icon-180.png"),
    (
        "docs/src/brand/social-preview-1280x640.png",
        "assets/brand/social-preview-1280x640.png",
    ),
];

/// `brand-check` — verify the brand kit and forbid references to retired
/// assets. Runs as part of `check`.
fn brand_check() -> Result<(), String> {
    step("brand-check");
    let root = root();
    let mut problems = Vec::new();

    for asset in BRAND_ASSETS {
        match fs::read(root.join(asset.path)) {
            Ok(bytes) => {
                if let Err(problem) = check_brand_asset(asset, &bytes) {
                    problems.push(format!("{}: {problem}", asset.path));
                }
            }
            Err(error) => problems.push(format!("{}: cannot read: {error}", asset.path)),
        }
    }

    for (mirror, source) in BRAND_MIRRORS {
        let mirror_path = root.join(mirror);
        let source_path = root.join(source);
        match (fs::read(&mirror_path), fs::read(&source_path)) {
            (Ok(mirror_bytes), Ok(source_bytes)) => {
                if mirror_bytes != source_bytes {
                    problems.push(format!(
                        "{mirror}: differs from {} (copy the brand file verbatim)",
                        source_path.display()
                    ));
                }
            }
            (Err(error), _) => problems.push(format!("{mirror}: cannot read: {error}")),
            (_, Err(error)) => problems.push(format!("{source}: cannot read: {error}")),
        }
    }

    problems.extend(retired_asset_references(&root)?);

    for problem in &problems {
        eprintln!("brand-check: {problem}");
    }
    if problems.is_empty() {
        println!(
            "brand-check: {} assets, {} docs mirrors, 0 retired references",
            BRAND_ASSETS.len(),
            BRAND_MIRRORS.len()
        );
        Ok(())
    } else {
        Err(format!("{} brand problem(s)", problems.len()))
    }
}

/// Apply one [`BrandCheck`] to the file bytes.
fn check_brand_asset(asset: &BrandAsset, bytes: &[u8]) -> Result<(), String> {
    match asset.check {
        BrandCheck::Svg => validate_svg(bytes),
        BrandCheck::Png(width, height) => {
            let (actual_width, actual_height) = png_dimensions(bytes)?;
            if (actual_width, actual_height) == (width, height) {
                Ok(())
            } else {
                Err(format!(
                    "expected {width}x{height} PNG, found {actual_width}x{actual_height}"
                ))
            }
        }
        BrandCheck::Alpha(width, height) => {
            let expected = usize::try_from(u64::from(width) * u64::from(height))
                .map_err(|_| "alpha mask size does not fit in usize".to_string())?;
            if bytes.len() == expected {
                Ok(())
            } else {
                Err(format!(
                    "expected {expected} bytes ({width}x{height} alpha), found {}",
                    bytes.len()
                ))
            }
        }
        BrandCheck::Ico => validate_ico(bytes),
    }
}

/// Check the PNG signature and return the dimensions from the IHDR chunk.
fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.len() < 24 {
        return Err("too short to be a PNG".to_string());
    }
    if bytes[..8] != PNG_SIGNATURE {
        return Err("bad PNG signature".to_string());
    }
    if &bytes[12..16] != b"IHDR" {
        return Err("PNG does not start with an IHDR chunk".to_string());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

/// Check the ICO directory header. Individual frames are not decoded.
fn validate_ico(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 6 {
        return Err("too short to be an ICO file".to_string());
    }
    if bytes[..4] != [0, 0, 1, 0] {
        return Err("bad ICO header".to_string());
    }
    let images = u16::from_le_bytes([bytes[4], bytes[5]]);
    if images == 0 {
        return Err("ICO contains no images".to_string());
    }
    Ok(())
}

/// Validate an SVG document as well-formed XML with an `<svg>` root.
fn validate_svg(bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("not UTF-8: {error}"))?;
    let root = validate_xml(text)?;
    if root == "svg" {
        Ok(())
    } else {
        Err(format!("root element is <{root}>, expected <svg>"))
    }
}

/// Minimal XML well-formedness check: matching tags, quoted attributes,
/// comments, CDATA, processing instructions, and declarations. It is
/// deliberately not a namespace-aware parser; the brand files are simple SVG.
fn validate_xml(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut stack: Vec<String> = Vec::new();
    let mut root: Option<String> = None;
    let mut finished = false;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            let next = text[index..]
                .find('<')
                .map_or(bytes.len(), |offset| index + offset);
            if stack.is_empty() && !text[index..next].trim().is_empty() {
                return Err(if finished {
                    "content after the root element".to_string()
                } else {
                    "content before the root element".to_string()
                });
            }
            index = next;
            continue;
        }
        let rest = &text[index..];
        if rest.starts_with("<?") {
            let end = rest
                .find("?>")
                .ok_or_else(|| "unterminated processing instruction".to_string())?;
            index += end + 2;
            continue;
        }
        if rest.starts_with("<!--") {
            let end = rest
                .find("-->")
                .ok_or_else(|| "unterminated comment".to_string())?;
            index += end + 3;
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            if stack.is_empty() {
                return Err("CDATA outside the root element".to_string());
            }
            let end = rest
                .find("]]>")
                .ok_or_else(|| "unterminated CDATA section".to_string())?;
            index += end + 3;
            continue;
        }
        if rest.starts_with("<!") {
            let end = rest
                .find('>')
                .ok_or_else(|| "unterminated declaration".to_string())?;
            index += end + 1;
            continue;
        }
        if rest.starts_with("</") {
            let end = rest
                .find('>')
                .ok_or_else(|| "unterminated closing tag".to_string())?;
            let name = rest[2..end].trim();
            if !is_xml_name(name) {
                return Err(format!("invalid closing tag `{name}`"));
            }
            let Some(open) = stack.pop() else {
                return Err(format!("closing </{name}> has no matching open tag"));
            };
            if open != name {
                return Err(format!("closing </{name}> does not match <{open}>"));
            }
            if stack.is_empty() {
                finished = true;
            }
            index += end + 1;
            continue;
        }

        let end = find_tag_end(rest)?;
        let inner = rest[1..end].trim();
        let self_closing = inner.ends_with('/');
        let inner = inner.trim_end_matches('/').trim_end();
        let name_end = inner.find(char::is_whitespace).unwrap_or(inner.len());
        let name = &inner[..name_end];
        if !is_xml_name(name) {
            return Err(format!("invalid tag name `{name}`"));
        }
        validate_attributes(&inner[name_end..])?;
        if stack.is_empty() {
            if finished {
                return Err("second root element".to_string());
            }
            if root.is_none() {
                root = Some(name.to_string());
            }
        }
        if self_closing {
            if stack.is_empty() {
                finished = true;
            }
        } else {
            stack.push(name.to_string());
        }
        index += end + 1;
    }
    if let Some(open) = stack.last() {
        return Err(format!("unclosed <{open}>"));
    }
    if finished {
        Ok(root.unwrap_or_default())
    } else {
        Err("no root element".to_string())
    }
}

/// Find the `>` that ends the tag starting at `rest[0]`, ignoring `>` inside
/// quoted attribute values.
fn find_tag_end(rest: &str) -> Result<usize, String> {
    let mut quote: Option<char> = None;
    for (offset, ch) in rest.char_indices().skip(1) {
        match quote {
            Some(open) => {
                if ch == open {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '>' => return Ok(offset),
                _ => {}
            },
        }
    }
    Err("unterminated tag".to_string())
}

/// Validate `name="value"` pairs in the attribute portion of a start tag.
fn validate_attributes(attributes: &str) -> Result<(), String> {
    let mut rest = attributes.trim();
    while !rest.is_empty() {
        let name_end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '=')
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        if !is_xml_name(name) {
            return Err(format!("invalid attribute name `{name}`"));
        }
        rest = rest[name_end..].trim_start();
        let Some(after_equals) = rest.strip_prefix('=') else {
            return Err(format!("attribute `{name}` has no value"));
        };
        rest = after_equals.trim_start();
        let Some(quote) = rest.chars().next() else {
            return Err(format!("attribute `{name}` has an empty value"));
        };
        if quote != '"' && quote != '\'' {
            return Err(format!("attribute `{name}` is not quoted"));
        }
        let value = &rest[1..];
        let value_end = value
            .find(quote)
            .ok_or_else(|| format!("attribute `{name}` has no closing quote"))?;
        if value[..value_end].contains('<') {
            return Err(format!("attribute `{name}` contains a raw `<`"));
        }
        rest = value[value_end + 1..].trim_start();
    }
    Ok(())
}

/// XML names are deliberately ASCII-only here; every brand asset is ASCII.
fn is_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == ':') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
}

/// Scan tracked and untracked-but-not-ignored files for retired asset names.
///
/// The list file itself necessarily contains the patterns, so it is skipped;
/// every other file in the repository is inspected.
fn retired_asset_references(root: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(root)
        .output()
        .map_err(|error| format!("run git ls-files: {error}"))?;
    if !output.status.success() {
        return Err("git ls-files failed; brand-check needs a git working tree".to_string());
    }
    let patterns: Vec<&[u8]> = RETIRED_ASSETS
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::as_bytes)
        .collect();
    let mut problems = Vec::new();
    for entry in output.stdout.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let relative = String::from_utf8_lossy(entry);
        if relative == "xtask/retired-assets.txt" {
            continue;
        }
        let bytes = match fs::read(root.join(relative.as_ref())) {
            Ok(bytes) => bytes,
            // A tracked file deleted in the working tree is not a reference;
            // the index may still name it until the deletion is staged.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                problems.push(format!("{relative}: cannot read: {error}"));
                continue;
            }
        };
        for pattern in &patterns {
            if contains_bytes(&bytes, pattern) {
                problems.push(format!(
                    "{relative}: references retired asset `{}`",
                    String::from_utf8_lossy(pattern)
                ));
            }
        }
    }
    Ok(problems)
}

/// Byte-string containment without pulling a dependency into `xtask`.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// `audit-unsafe` — inventory `unsafe` in every Rust source tree.
///
/// Every `unsafe { ... }` block and `unsafe impl` must have a `SAFETY:` comment
/// in the immediately preceding lines. Unused `unsafe fn` items and naked
/// attributes are counted separately; their contracts are documented in the
/// generated inventory.
fn audit_unsafe() -> Result<(), String> {
    step("audit unsafe");
    let root = root();
    let mut files = Vec::new();
    for directory in ["kernel/src", "crates", "userland", "fuzz/fuzz_targets"] {
        collect_rust_files(&root.join(directory), &mut files)?;
    }
    files.sort();

    let mut modules: BTreeMap<String, UnsafeCounts> = BTreeMap::new();
    let mut problems: Vec<String> = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
        let lines: Vec<&str> = text.lines().collect();
        let module = module_name(&root, file);
        let counts = modules.entry(module.clone()).or_default();
        for (index, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                continue;
            }
            let (category, token) = if line.contains("unsafe impl") {
                (Category::Impl, "unsafe impl")
            } else if line.contains("unsafe {") {
                (Category::Block, "unsafe {")
            } else if line.contains("#[unsafe(") {
                (Category::Item, "#[unsafe(")
            } else if line.contains("unsafe fn") || line.contains("unsafe extern \"C\" fn") {
                (Category::Item, "unsafe fn")
            } else {
                continue;
            };
            let context = lines[index.saturating_sub(12)..index].join("\n");
            let documented = context.contains("SAFETY:")
                || context.contains("# Safety")
                || (category == Category::Item
                    && (context.contains("Register/stack contract")
                        || context.contains("// Contract")));
            match category {
                Category::Block => counts.blocks += 1,
                Category::Impl => counts.impls += 1,
                Category::Item => counts.items += 1,
            }
            if documented {
                match category {
                    Category::Block => counts.blocks_documented += 1,
                    Category::Impl => counts.impls_documented += 1,
                    Category::Item => counts.items_documented += 1,
                }
            } else if category != Category::Item {
                problems.push(format!(
                    "{}:{}: `{token}` has no SAFETY comment",
                    file.strip_prefix(&root).unwrap_or(file).display(),
                    index + 1
                ));
            }
        }
    }

    let mut total = UnsafeCounts::default();
    for counts in modules.values() {
        total.blocks += counts.blocks;
        total.blocks_documented += counts.blocks_documented;
        total.impls += counts.impls;
        total.impls_documented += counts.impls_documented;
        total.items += counts.items;
        total.items_documented += counts.items_documented;
    }

    let mut inventory = String::new();
    inventory.push_str(
        "# Unsafe-code inventory\n\n\
         Generated by `cargo xtask audit-unsafe`. Do not edit by hand.\n\n\
         Every `unsafe { ... }` block and `unsafe impl` must be preceded by a\n\
         `// SAFETY:` comment stating the invariant that makes it sound. The\n\
         audit fails the gate when one is missing. Unsafe functions and\n\
         `#[unsafe(...)]` attributes carry register/stack or caller contracts;\n\
         they are listed separately and included in the total.\n\n",
    );
    inventory.push_str("| Module | Blocks | Documented | Impls | Documented | Items | Total |\n");
    inventory.push_str("|---|---:|---:|---:|---:|---:|---:|\n");
    for (module, counts) in &modules {
        inventory.push_str(&format!(
            "| `{module}` | {} | {} | {} | {} | {} | {} |\n",
            counts.blocks,
            counts.blocks_documented,
            counts.impls,
            counts.impls_documented,
            counts.items,
            counts.total()
        ));
    }
    inventory.push_str(&format!(
        "| **total** | **{}** | **{}** | **{}** | **{}** | **{}** | **{}** |\n",
        total.blocks,
        total.blocks_documented,
        total.impls,
        total.impls_documented,
        total.items,
        total.total()
    ));

    let directory = root.join("docs/security");
    fs::create_dir_all(&directory).map_err(|e| format!("create docs/security: {e}"))?;
    fs::write(directory.join("unsafe-inventory.md"), &inventory)
        .map_err(|e| format!("write unsafe inventory: {e}"))?;

    println!(
        "unsafe: {} blocks ({} documented), {} impls ({} documented), {} items; {} module(s)",
        total.blocks,
        total.blocks_documented,
        total.impls,
        total.impls_documented,
        total.items,
        modules.len()
    );
    if problems.is_empty() {
        println!("audit-unsafe: every unsafe block/impl has a SAFETY comment");
        Ok(())
    } else {
        for problem in &problems {
            eprintln!("audit-unsafe: {problem}");
        }
        Err(format!(
            "{} unsafe block(s)/impl(s) lack a SAFETY comment",
            problems.len()
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Block,
    Impl,
    Item,
}

#[derive(Default)]
struct UnsafeCounts {
    blocks: usize,
    blocks_documented: usize,
    impls: usize,
    impls_documented: usize,
    items: usize,
    items_documented: usize,
}

impl UnsafeCounts {
    fn total(&self) -> usize {
        self.blocks + self.impls + self.items
    }
}

/// Recursively collect `.rs` files below `directory`.
fn collect_rust_files(directory: &Path, output: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("read {}: {error}", directory.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", directory.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, output)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            output.push(path);
        }
    }
    Ok(())
}

/// Turn a source path into a stable module label.
fn module_name(root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file);
    let parts: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let (crate_name, rest) = match parts.as_slice() {
        [first, name, ..] if first == "crates" || first == "userland" => {
            (name.clone(), parts[2..].to_vec())
        }
        [first, ..] if first == "kernel" || first == "xtask" => {
            (first.clone(), parts[1..].to_vec())
        }
        [first, ..] if first == "fuzz" => (String::from("fuzz"), parts[1..].to_vec()),
        _ => (String::from("workspace"), parts.clone()),
    };
    let mut rest = rest;
    if rest
        .first()
        .is_some_and(|part| part == "src" || part == "fuzz_targets")
    {
        rest.remove(0);
    }
    let last = rest.pop().unwrap_or_default();
    let stem = last.strip_suffix(".rs").unwrap_or(&last).to_string();
    if stem != "lib" && stem != "main" {
        rest.push(stem);
    }
    if rest.is_empty() {
        crate_name
    } else {
        format!("{crate_name}::{}", rest.join("::"))
    }
}

/// `loom` — model-check `centaur-lock`'s ticket protocol and `centaur-ring`'s
/// SPSC publisher on the host.
fn loom() -> Result<(), String> {
    step("loom (centaur-lock)");
    let status = Command::new("cargo")
        .args(["test", "-p", "centaur-lock", "--lib", "loom_tests"])
        .env("RUSTFLAGS", "--cfg loom")
        .current_dir(root())
        .status()
        .map_err(|e| format!("failed to run loom tests: {e}"))?;
    if !status.success() {
        return Err(format!("loom tests exited with status {status}"));
    }

    step("loom (centaur-ring)");
    let status = Command::new("cargo")
        .args(["test", "-p", "centaur-ring", "--lib", "loom"])
        .env("RUSTFLAGS", "--cfg loom")
        .current_dir(root())
        .status()
        .map_err(|e| format!("failed to run ring loom tests: {e}"))?;
    if !status.success() {
        return Err(format!("ring loom tests exited with status {status}"));
    }

    step("loom (centaur-sched)");
    let status = Command::new("cargo")
        .args(["test", "-p", "centaur-sched", "--lib", "loom"])
        .env("RUSTFLAGS", "--cfg loom")
        .current_dir(root())
        .status()
        .map_err(|e| format!("failed to run sched loom tests: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("sched loom tests exited with status {status}"))
    }
}

/// `iso [--features a,b] [--output PATH]` — build the kernel and assemble a
/// hybrid BIOS+UEFI ISO.
fn iso(args: &[String]) -> Result<(), String> {
    let mut test = args.iter().any(|arg| arg == "--test");
    let requested = parse_features(args)?;
    if !requested.is_empty() && !test {
        println!("xtask: --features implies --test; building the test image");
        test = true;
    }
    let mut features = Vec::new();
    if test {
        features.push("selftest");
        features.push("checkpoints");
    }
    features.extend(requested.iter().copied());
    if let Some(output) = parse_iso_output(args)? {
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create output dir: {e}"))?;
        }
        if let Ok(mut guard) = ISO_OVERRIDE.lock() {
            *guard = Some(output);
        }
    }
    let iso_path = current_iso();
    step(if test {
        "build kernel (release, test)"
    } else {
        "build kernel (release, product)"
    });
    kernel("build", &["--release"], &features)?;

    step(if test {
        "build userland (release, test)"
    } else {
        "build userland (release, product)"
    });
    let user_features: &[&str] = if test { &["selftest"] } else { &[] };
    userland_package_in(None, "centaur-init", "build", &["--release"], user_features)?;
    userland_package_in(
        None,
        "centaur-utils",
        "build",
        &["--release"],
        user_features,
    )?;

    step("assemble ISO");
    let root = root();
    let limine = limine_dir();
    let iso_root = root.join(ISO_ROOT);

    if iso_root.exists() {
        fs::remove_dir_all(&iso_root).map_err(|e| format!("remove {ISO_ROOT}: {e}"))?;
    }
    for sub in ["boot/limine", "EFI/BOOT"] {
        fs::create_dir_all(iso_root.join(sub)).map_err(|e| format!("mkdir {sub}: {e}"))?;
    }

    let kernel_elf = root
        .join("target/x86_64-centaur-kernel/release")
        .join(KERNEL_BIN);
    fs::copy(&kernel_elf, iso_root.join("boot").join(KERNEL_BIN))
        .map_err(|e| format!("copy kernel: {e}"))?;

    let init_elf = root
        .join("target/x86_64-centaur-user/release")
        .join(INIT_BIN);
    let init_bytes = fs::read(&init_elf).map_err(|e| format!("read init: {e}"))?;

    step("build initramfs");
    let hello = b"hello from userland\n";
    let mut services = String::from(
        "# CentaurOS services\n\
# A crashing service exercises restart with backoff.\n\
crasher /bin/crasher\n\
# Started only when /etc/interactive is present.\n\
shell /bin/shell\n",
    );
    if NETTEST_ISO.load(Ordering::Relaxed) {
        services.push_str("chttpd /bin/chttpd net\n");
    }
    let policy = b"# Maximum capabilities a role may hold.\n\
default_read = []\n\
default_write = []\n\
default_net = false\n\
default_spawn = false\n\
default_trace = false\n\
\n\
[role.user]\n\
read = [\"/etc\", \"/bin\"]\n\
write = []\n\
net = false\n\
spawn = false\n\
trace = false\n\
\n\
[role.service]\n\
read = [\"/etc\", \"/bin\"]\n\
write = []\n\
net = true\n\
spawn = false\n\
trace = false\n";
    let denied = b"name = \"denied\"\n\
version = \"1.0.0\"\n\
role = \"user\"\n\
optional = false\n\
fs_read = [\"/secret\"]\n\
fs_write = []\n\
net = true\n\
spawn = true\n\
trace = false\n";
    let optional = b"name = \"optional\"\n\
version = \"1.0.0\"\n\
role = \"user\"\n\
optional = true\n\
fs_read = [\"/secret\", \"/etc\"]\n\
fs_write = []\n\
net = false\n\
spawn = false\n\
trace = true\n";
    let service_manifest = b"name = \"chttpd\"\n\
version = \"1.0.0\"\n\
role = \"service\"\n\
optional = false\n\
fs_read = [\"/etc\"]\n\
fs_write = []\n\
net = true\n\
spawn = false\n\
trace = false\n";
    let allowed = b"name = \"hello\"\n\
version = \"1.0.0\"\n\
role = \"user\"\n\
optional = false\n\
fs_read = [\"/etc\"]\n\
fs_write = []\n\
net = false\n\
spawn = false\n\
trace = false\n";
    let script = b"# Utility regression script. `expect` compares captured output.\n\
uname\n\
expect CentaurOS\n\
echo hello\n\
expect hello\n\
/bin/ls / | where size > 1kb\n\
expect big.log\n\
expect wide.dat\n\
stat etc/hello.txt\n\
expect size\n\
cat etc/hello.txt\n\
expect hello from userland\n\
hexdump etc/hello.txt\n\
expect 00000000\n\
true && echo and-ok\n\
expect and-ok\n\
false || echo or-ok\n\
expect or-ok\n\
false\n\
echo $?\n\
expect 1\n\
let n = 2 + 3\n\
echo $n\n\
expect 5\n\
if test $n -eq 5 {\n\
  echo if-ok\n\
}\n\
expect if-ok\n\
for x in a b {\n\
  echo $x\n\
}\n\
expect b\n\
def greet(name) {\n\
  echo hi $name\n\
}\n\
greet cen\n\
expect hi cen\n\
echo <<< value\n\
expect value\n\
echo redirected > etc/redirect.txt\n\
cat etc/redirect.txt\n\
expect redirected\n\
echo hello | grep hello\n\
expect hello\n\
echo b > etc/sort.txt\n\
echo a >> etc/sort.txt\n\
cat etc/sort.txt | sort\n\
expect a\n\
cat etc/sort.txt | uniq\n\
expect a\n\
cat etc/sort.txt | wc\n\
expect 2\n\
head -n 1 etc/hello.txt\n\
expect hello\n\
echo appended >> etc/hello.txt\n\
tail -n 1 etc/hello.txt\n\
expect appended\n\
echo alpha:beta | cut -d : -f 2\n\
expect beta\n\
echo abc | tr a-z A-Z\n\
expect ABC\n\
echo one > etc/one.txt\n\
echo two > etc/two.txt\n\
diff etc/one.txt etc/two.txt\n\
expect two\n\
find etc -name hello.txt\n\
expect hello.txt\n\
tree etc\n\
expect hello.txt\n\
du etc\n\
expect etc\n\
df\n\
expect initramfs\n\
which ls\n\
expect /bin/ls\n\
env\n\
expect CENTAUR\n\
sleep 0\n\
cat etc/hello.txt | less --cat\n\
expect hello from userland\n\
carc create etc/test.carc etc/hello.txt\n\
carc list etc/test.carc\n\
expect hello.txt\n\
carc extract etc/test.carc etc/carcout\n\
cat etc/carcout/etc/hello.txt\n\
expect hello from userland\n\
ctop --once\n\
expect pid\n\
watch -n 0 -c 1 echo watched\n\
expect Every\n\
ps\n\
expect init\n\
free\n\
expect total\n\
uptime\n\
expect up\n\
date\n\
expect 20\n";
    let big_log = vec![b'X'; 2048];
    let wide = vec![b'W'; 4096];
    let small = b"small file\n\n";

    let mut files: Vec<(String, u32, Vec<u8>)> = Vec::new();
    let dir = |name: &str| (String::from(name), 0o040755, Vec::new());
    let file = |name: &str, data: &[u8], executable: bool| {
        (
            String::from(name),
            0o100000 | if executable { 0o755 } else { 0o644 },
            data.to_vec(),
        )
    };
    files.push(dir("bin"));
    files.push(file("bin/init", &init_bytes, true));
    let binaries = if test { USER_BINS } else { PRODUCT_BINS };
    for binary in binaries {
        let path = root.join("target/x86_64-centaur-user/release").join(binary);
        let data = fs::read(&path).map_err(|e| format!("read {binary}: {e}"))?;
        files.push(file(&format!("bin/{binary}"), &data, true));
    }
    files.push(dir("etc"));
    files.push(file("etc/hello.txt", hello, false));
    if !test {
        let boot_config = fs::read(root.join("boot/boot.toml"))
            .map_err(|e| format!("read boot/boot.toml: {e}"))?;
        files.push(file("etc/boot.toml", &boot_config, false));
    }
    if test {
        files.push(dir("etc/manifests"));
        files.push(file("etc/services", services.as_bytes(), false));
        files.push(file("etc/policy.toml", policy, false));
        files.push(file("etc/manifests/denied.toml", denied, false));
        files.push(file("etc/manifests/optional.toml", optional, false));
        files.push(file("etc/manifests/hello.toml", allowed, false));
        files.push(file("etc/manifests/chttpd.toml", service_manifest, false));
        files.push(file("etc/utiltest.script", script, false));
        files.push(file("big.log", &big_log, false));
        files.push(file("wide.dat", &wide, false));
        files.push(file("small.txt", small, false));
        if INTERACTIVE_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/interactive", b"1\n", false));
        }
        if POWEROFF_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/poweroff", b"1\n", false));
        }
        if NETTEST_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/nettest", nettest_target().as_bytes(), false));
        }
        if SYSFUZZ_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/sysfuzz", b"300 0x5EED123456789ABC\n", false));
        }
        if TRACETEST_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/tracetest", b"1\n", false));
        }
        if BENCH_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/bench", b"1\n", false));
        }
        if R4FPU_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/r4fpu", b"1\n", false));
        }
        if R4FPU_AVX_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/r4fpu-avx", b"1\n", false));
        }
        if R4SMP_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/r4smp", b"1\n", false));
        }
        if R4KILL_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/r4kill", b"1\n", false));
        }
        if R5_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/r5", b"1\n", false));
        }
        if R6PIPE_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/r6pipe", b"1\n", false));
        }
        if THREADRET_ISO.load(Ordering::Relaxed) {
            files.push(file("etc/threadret", b"1\n", false));
        }
    }

    let entries: Vec<centaur_vfs::cpio::Entry<'_>> = files
        .iter()
        .map(|(name, mode, data)| centaur_vfs::cpio::Entry {
            name: name.as_str(),
            mode: *mode,
            data,
        })
        .collect();
    let archive = centaur_vfs::cpio::encode(&entries);
    fs::write(iso_root.join("boot").join("initramfs.cpio"), &archive)
        .map_err(|e| format!("write initramfs: {e}"))?;
    println!(
        "initramfs: {} bytes, {} entries",
        archive.len(),
        entries.len()
    );

    let cmdline_override = QTEST_CMDLINE.lock().ok().and_then(|guard| guard.clone());
    if let Some(cmdline) = cmdline_override {
        let config = format!(
            "timeout: 0\n\
\n\
/CentaurOS (qtest cmdline)\n\
    protocol: limine\n\
    kaslr: no\n\
    kernel_path: boot():/boot/chiron\n\
    module_path: boot():/boot/initramfs.cpio\n\
    cmdline: {cmdline}\n\
\n\
/CentaurOS (Chiron)\n\
    protocol: limine\n\
    kaslr: yes\n\
    kernel_path: boot():/boot/chiron\n\
    module_path: boot():/boot/initramfs.cpio\n\
    cmdline: root=virtio\n"
        );
        fs::write(iso_root.join("boot/limine.conf"), config)
            .map_err(|e| format!("write qtest cmdline limine.conf: {e}"))?;
    } else if AHCI_ROOT_ISO.load(Ordering::Relaxed) {
        let config = "timeout: 0\n\
\n\
/CentaurOS (AHCI root)\n\
    protocol: limine\n\
    kaslr: yes\n\
    kernel_path: boot():/boot/chiron\n\
    module_path: boot():/boot/initramfs.cpio\n\
    cmdline: root=ahci\n\
\n\
/CentaurOS (Chiron)\n\
    protocol: limine\n\
    kaslr: yes\n\
    kernel_path: boot():/boot/chiron\n\
    module_path: boot():/boot/initramfs.cpio\n\
    cmdline: root=virtio\n";
        fs::write(iso_root.join("boot/limine.conf"), config)
            .map_err(|e| format!("write AHCI-root limine.conf: {e}"))?;
    } else if ROLLBACK_ISO.load(Ordering::Relaxed) {
        // The rollback entry becomes entry 0, which Limine boots by default.
        let config = "timeout: 0\n\
\n\
/CentaurOS (snapshot rollback)\n\
    protocol: limine\n\
    kaslr: yes\n\
    kernel_path: boot():/boot/chiron\n\
    module_path: boot():/boot/initramfs.cpio\n\
    cmdline: root=virtio snapshot=base\n\
\n\
/CentaurOS (Chiron)\n\
    protocol: limine\n\
    kaslr: yes\n\
    kernel_path: boot():/boot/chiron\n\
    module_path: boot():/boot/initramfs.cpio\n\
    cmdline: root=virtio\n";
        fs::write(iso_root.join("boot/limine.conf"), config)
            .map_err(|e| format!("write rollback limine.conf: {e}"))?;
    } else {
        fs::copy(
            root.join("boot/limine.conf"),
            iso_root.join("boot/limine.conf"),
        )
        .map_err(|e| format!("copy limine.conf: {e}"))?;
    }

    for f in [
        "limine-bios.sys",
        "limine-bios-cd.bin",
        "limine-uefi-cd.bin",
    ] {
        fs::copy(limine.join(f), iso_root.join("boot/limine").join(f))
            .map_err(|e| format!("copy {f}: {e}"))?;
    }
    for f in ["BOOTX64.EFI", "BOOTIA32.EFI"] {
        fs::copy(limine.join(f), iso_root.join("EFI/BOOT").join(f))
            .map_err(|e| format!("copy {f}: {e}"))?;
    }

    step("xorriso");
    let iso_arg = iso_path.to_string_lossy().into_owned();
    let epoch = source_date_epoch();
    // xorriso does not apply SOURCE_DATE_EPOCH to Rock Ridge directory
    // records, so normalise every staged file and directory first.
    let stamp = format!("@{epoch}");
    run(
        "find",
        &[ISO_ROOT, "-exec", "touch", "-h", "-d", &stamp, "{}", "+"],
    )?;
    let mut xorriso = Command::new("xorriso");
    xorriso.args([
        "-as",
        "mkisofs",
        "-R",
        "-r",
        "-J",
        "-b",
        "boot/limine/limine-bios-cd.bin",
        "-no-emul-boot",
        "-boot-load-size",
        "4",
        "-boot-info-table",
        "-hfsplus",
        "-apm-block-size",
        "2048",
        "--efi-boot",
        "boot/limine/limine-uefi-cd.bin",
        "-efi-boot-part",
        "--efi-boot-image",
        "--protective-msdos-label",
        ISO_ROOT,
        "-o",
        &iso_arg,
    ]);
    xorriso
        .env("SOURCE_DATE_EPOCH", epoch.to_string())
        .current_dir(&root);
    let status = xorriso
        .status()
        .map_err(|e| format!("failed to run xorriso: {e}"))?;
    if !status.success() {
        return Err(format!("xorriso exited with status {status}"));
    }

    step("limine bios-install");
    run("limine", &["bios-install", &iso_arg])?;

    Ok(())
}

/// Parse `--output PATH` for `iso`.
fn parse_iso_output(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--output" {
            let path = args.get(index + 1).ok_or("--output requires a path")?;
            let path = PathBuf::from(path);
            return Ok(Some(if path.is_absolute() {
                path
            } else {
                root().join(path)
            }));
        }
        index += 1;
    }
    Ok(None)
}

/// Build identifier injected into the kernel and userland: short git hash and
/// commit date. Both parts come from git so a rebuild at the same commit is
/// reproducible; a source tarball falls back to `unknown unknown`.
fn build_id() -> String {
    let short = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(root())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| String::from("unknown"));
    let date = Command::new("git")
        .args(["show", "-s", "--format=%cs", "HEAD"])
        .current_dir(root())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| String::from("unknown"));
    format!("{short} {date}")
}

/// The timestamp used for reproducible ISO metadata.
fn source_date_epoch() -> i64 {
    if let Ok(value) = env::var("SOURCE_DATE_EPOCH") {
        if let Ok(epoch) = value.parse::<i64>() {
            return epoch;
        }
    }
    if let Ok(output) = Command::new("git")
        .args(["show", "-s", "--format=%ct", "HEAD"])
        .current_dir(root())
        .output()
    {
        if let Ok(text) = String::from_utf8(output.stdout) {
            if let Ok(epoch) = text.trim().parse::<i64>() {
                return epoch;
            }
        }
    }
    1_700_000_000
}

/// `run [--bios] [--headless] [--gdb] [--smp N] [--kvm|--no-kvm]` — boot the ISO
/// under QEMU (UEFI by default), wiring the serial port to stdio.
fn run_qemu(args: &[String]) -> Result<(), String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_run_help();
        return Ok(());
    }

    let mut config = RunConfig {
        bios: false,
        headless: false,
        gdb: false,
        memory_mb: 1024,
        smp: 4,
        accel: Accel::Tcg,
        cpu: None,
    };
    let mut accel_given = false;
    let mut test_image = false;
    let mut disk_choice: Option<PathBuf> = None;
    let mut disk_given = false;
    let mut no_disk = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--test-image" => test_image = true,
            "--bios" => config.bios = true,
            "--headless" => config.headless = true,
            "--gdb" => config.gdb = true,
            "--kvm" => {
                config.accel = Accel::Kvm;
                accel_given = true;
            }
            "--no-kvm" => {
                config.accel = Accel::Tcg;
                accel_given = true;
            }
            "--no-disk" => no_disk = true,
            "--disk" => {
                i += 1;
                let value = args.get(i).ok_or("--disk requires a path")?;
                let path = PathBuf::from(value);
                disk_choice = Some(if path.is_absolute() {
                    path
                } else {
                    root().join(path)
                });
                disk_given = true;
            }
            "--accel" => {
                i += 1;
                let value = args.get(i).ok_or("--accel requires kvm or tcg")?;
                config.accel = Accel::parse(value)
                    .ok_or_else(|| format!("unknown --accel value `{value}`"))?;
                accel_given = true;
            }
            "--smp" => {
                i += 1;
                config.smp = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .filter(|count: &u32| *count > 0)
                    .ok_or("--smp requires a positive integer")?;
            }
            "--cpu" => {
                i += 1;
                config.cpu = Some(args.get(i).cloned().ok_or("--cpu requires a model name")?);
            }
            other => return Err(format!("unknown `run` flag: {other}")),
        }
        i += 1;
    }
    if no_disk && disk_given {
        return Err("--disk and --no-disk are mutually exclusive".to_string());
    }
    if accel_given {
        println!("xtask: accelerator: {} (forced)", config.accel.label());
    } else {
        config.accel = default_accel();
    }

    // A product run gets a persistent disk by default; the legacy test image
    // keeps its old no-disk default unless the user asks for one.
    let disk = if no_disk {
        None
    } else if disk_given {
        disk_choice
    } else if test_image {
        None
    } else {
        Some(root().join("target/centaur-root.img"))
    };

    if test_image {
        step("build test image (release)");
        iso_test(&[])?;
    } else {
        step("build product image (release)");
        iso(&[])?;
    }

    if let Some(path) = &disk {
        if path.exists() {
            println!("xtask: disk: {} (existing)", path.display());
        } else {
            step("create run disk");
            let disk_arg = path.display().to_string();
            if test_image {
                mkdisk(&[
                    "--path".to_string(),
                    disk_arg,
                    "--size-mb".to_string(),
                    "64".to_string(),
                    "--full".to_string(),
                    "--interactive".to_string(),
                ])?;
            } else {
                mkdisk(&[
                    "--product".to_string(),
                    "--path".to_string(),
                    disk_arg,
                    "--size-mb".to_string(),
                    "64".to_string(),
                ])?;
            }
        }
    }

    step("run");
    let mut cmd = qemu_command(&config, None)?;
    if !config.headless {
        let display = qemu_display()?;
        if display == "sdl" {
            println!("xtask: display: sdl (GTK unavailable)");
        } else {
            println!("xtask: display: {display}");
        }
        cmd.arg("-display").arg(display);
    }
    cmd.arg("-netdev")
        .arg("user,id=net0,hostfwd=tcp::8080-:80,hostfwd=tcp::2222-:2222")
        .arg("-device")
        .arg("virtio-net-pci,netdev=net0");
    if let Some(path) = &disk {
        cmd.arg("-drive")
            .arg(format!(
                "if=none,id=run0,format=raw,file={}",
                path.display()
            ))
            .arg("-device")
            .arg("virtio-blk-pci,drive=run0");
    }

    let status = cmd.status().map_err(|e| format!("run QEMU: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("QEMU exited with status {status}"))
    }
}

/// Print `cargo xtask run --help`.
fn print_run_help() {
    println!(
        r#"
CentaurOS product boot

Usage: cargo xtask run [options]

Options:
  --test-image        boot the legacy development/test image instead of the product image
  --disk PATH         attach a persistent CentaurFS disk; created on first use
  --no-disk           do not attach a disk (the product default is target/centaur-root.img)
  --bios              use SeaBIOS instead of UEFI/OVMF
  --headless          no window; serial stays on stdio
  --gdb               wait for a debugger (-s -S)
  --smp N             virtual CPUs (default 4)
  --kvm               force KVM
  --no-kvm            force TCG
  --accel kvm|tcg     accelerator (alternative to --kvm/--no-kvm)
  --cpu MODEL         QEMU CPU model
  -h, --help          this help

Defaults: product image, GTK then SDL, 4 vCPUs, 1 GiB, user networking with
hostfwd 8080->80 and 2222->2222, persistent disk target/centaur-root.img.
"#
    );
}

/// Pick a graphical QEMU backend: GTK when available, otherwise SDL.
fn qemu_display() -> Result<&'static str, String> {
    let output = Command::new("qemu-system-x86_64")
        .args(["-display", "help"])
        .output()
        .map_err(|e| format!("probe QEMU displays: {e}"))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if text.lines().any(|line| line.trim() == "gtk") {
        Ok("gtk")
    } else if text.lines().any(|line| line.trim() == "sdl") {
        Ok("sdl")
    } else {
        Err("neither GTK nor SDL display is available; use --headless".to_string())
    }
}

/// `qtest [--case normal|panic|double-fault|ro-page|stack-overflow|lockdep|input|virtio-blk|nvme|shutdown|all]`
/// — boot headless and verify serial markers and the QEMU exit code.
///
/// The default (`all`) runs every case, rebuilding the ISO with the matching
/// kernel feature in between. Device cases attach a scratch raw image under
/// `target/`; the input case drives `sendkey` through a QEMU monitor socket.
fn qtest(args: &[String]) -> Result<(), String> {
    let mut index = 0;
    let mut matrix = false;
    let mut repeat = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            "--smp" => {
                QTEST_SMP.store(
                    args.get(index + 1)
                        .and_then(|s| s.parse().ok())
                        .ok_or("--smp requires a numeric argument")?,
                    Ordering::Relaxed,
                );
                QTEST_SMP_GIVEN.store(true, Ordering::Relaxed);
                index += 1;
            }
            "--iso" => {
                let path = args.get(index + 1).ok_or("--iso requires a path")?;
                let path = PathBuf::from(path);
                let path = if path.is_absolute() {
                    path
                } else {
                    root().join(path)
                };
                if let Ok(mut guard) = QTEST_ISO.lock() {
                    *guard = Some(path);
                }
                index += 1;
            }
            "--accel" => {
                let value = args.get(index + 1).ok_or("--accel requires kvm or tcg")?;
                let accel = Accel::parse(value)
                    .ok_or_else(|| format!("unknown --accel value `{value}`"))?;
                if let Ok(mut guard) = QTEST_ACCEL.lock() {
                    *guard = Some(accel);
                }
                index += 1;
            }
            "--cpu" => {
                let value = args.get(index + 1).ok_or("--cpu requires a model name")?;
                if let Ok(mut guard) = QTEST_CPU.lock() {
                    *guard = Some(value.clone());
                }
                index += 1;
            }
            "--repeat" => {
                repeat = args
                    .get(index + 1)
                    .and_then(|s| s.parse().ok())
                    .filter(|count: &usize| *count > 0)
                    .ok_or("--repeat requires a positive integer")?;
                index += 1;
            }
            "--matrix" => matrix = true,
            _ => {}
        }
        index += 1;
    }
    let outcome = if matrix {
        qtest_matrix()
    } else {
        let case = parse_case(args)?;
        run_cases(&case, repeat)
    };
    let report = write_qtest_reports();
    match (outcome, report) {
        (Err(outcome), Err(report)) => Err(format!("{outcome}\n{report}")),
        (Err(outcome), Ok(())) => Err(outcome),
        (Ok(()), Err(report)) => Err(report),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// One tracked expected failure: the phase that fixes it and why.
#[derive(Clone, Debug)]
struct ExpectedFail {
    phase: String,
    reason: String,
}

/// Read `tests/expected-fail.txt`.
///
/// Format: one `case phase reason...` line per entry; `#` starts a comment.
fn expected_failures() -> BTreeMap<String, ExpectedFail> {
    let mut map = BTreeMap::new();
    let path = root().join("tests/expected-fail.txt");
    let Ok(text) = fs::read_to_string(&path) else {
        return map;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(case), Some(phase)) = (fields.next(), fields.next()) else {
            eprintln!(
                "qtest: ignoring malformed expected-fail line in {}: {line}",
                path.display()
            );
            continue;
        };
        let reason = fields.collect::<Vec<_>>().join(" ");
        if reason.is_empty() {
            eprintln!(
                "qtest: ignoring expected-fail line without a reason in {}: {line}",
                path.display()
            );
            continue;
        }
        map.insert(
            case.to_string(),
            ExpectedFail {
                phase: phase.to_string(),
                reason,
            },
        );
    }
    map
}

/// Run one case (or the default `all` set) `repeat` times.
///
/// Failures do not abort the sweep: a flake hunt needs every iteration to run
/// so the harness can report a rate. The command still fails at the end if any
/// iteration failed.
fn run_cases(case: &str, repeat: usize) -> Result<(), String> {
    let names: Vec<&str> = if case == "all" {
        DEFAULT_CASES.to_vec()
    } else {
        vec![case]
    };
    let mut failures = Vec::new();
    let expected = expected_failures();
    let mut record = |name: &str, iteration: usize, result: Result<(), String>| match (
        result,
        expected.get(name),
    ) {
        (Ok(()), Some(entry)) => {
            let line = format!(
                    "case={name} iteration={iteration}: unexpectedly passed; remove it from tests/expected-fail.txt (was expected to fail in {})",
                    entry.phase
                );
            eprintln!("qtest failure: {line}");
            failures.push(line);
        }
        (Err(error), Some(entry)) => {
            println!(
                "qtest case '{name}' failed as expected ({}, -smp {}): {}",
                entry.phase,
                QTEST_SMP.load(Ordering::Relaxed),
                entry.reason
            );
            eprintln!("qtest expected failure: case={name} iteration={iteration}: {error}");
        }
        (Err(error), None) => {
            let line = format!("case={name} iteration={iteration}: {error}");
            eprintln!("qtest failure: {line}");
            failures.push(line);
        }
        (Ok(()), None) => {}
    };

    if names.len() == 1 && repeat > 1 {
        // Build the case once and reuse the image. Rebuilding between
        // iterations makes the host busy (cargo, xorriso, limine) while the
        // next guest boots, which perturbs timing-sensitive self-tests.
        let name = names[0];
        record(name, 1, run_case_recorded(name, 1));
        let cached = root().join(format!("target/qtest-repeat-{name}.iso"));
        fs::copy(current_iso(), &cached).map_err(|e| format!("cache repeat ISO: {e}"))?;
        let previous = QTEST_ISO
            .lock()
            .ok()
            .and_then(|mut guard| guard.replace(cached));
        for iteration in 2..=repeat {
            record(name, iteration, run_case_recorded(name, iteration));
        }
        if let Ok(mut guard) = QTEST_ISO.lock() {
            *guard = previous;
        }
    } else {
        for iteration in 1..=repeat {
            for name in &names {
                record(name, iteration, run_case_recorded(name, iteration));
            }
        }
    }
    if repeat > 1 || names.len() > 1 {
        print_repeat_table(&names, repeat);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "qtest had {} failure(s) over {} iteration(s):\n{}",
            failures.len(),
            repeat,
            failures.join("\n")
        ))
    }
}

/// The cases run by `qtest --case all`.
const DEFAULT_CASES: &[&str] = &[
    "normal",
    "thread-ret",
    "r4-kill",
    "panic",
    "double-fault",
    "ro-page",
    "stack-overflow",
    "lockdep",
    "cpu-max",
    "xapic",
    "invtsc",
    "no-invtsc",
    "no-tsc-deadline",
    "hpet-off",
    "pat",
    "input",
    "virtio-blk",
    "nvme",
    "ahci",
    "ahci-poll",
    "usb-input",
    "usb-hub",
    "cfs-ahci",
    "net-arp",
    "net-stack",
    "net-tcp",
    "net-http",
    "kaslr",
    "negative",
    "sysfuzz",
    "shutdown",
    "cfs",
    "cfs-full",
    "cfs-rollback",
    "cfs-shell",
    "cfs-net",
    "shell",
    "power-init",
    "smp",
    "bootprofile",
    "hwinfo",
    "bootopts",
    "quiet",
    "nox2apic",
    "nomsi",
    "console-fb",
    "splash",
    "splash-panic",
    "splash-off",
    "splash-verbose",
    "splash-shell",
    "logcat",
    "product-boot",
    "product-persist",
];

/// One qtest case function.
type CaseFn = fn() -> Result<(), String>;

/// Map a case name to its implementation.
fn case_function(case: &str) -> Option<CaseFn> {
    let function: CaseFn = match case {
        "normal" => normal_case,
        "panic" => panic_case,
        "double-fault" => double_fault_case,
        "ro-page" => ro_page_case,
        "stack-overflow" => stack_overflow_case,
        "lockdep" => lockdep_case,
        "cpu-max" => cpu_max_case,
        "xapic" => xapic_case,
        "invtsc" => invtsc_case,
        "no-invtsc" => no_invtsc_case,
        "no-tsc-deadline" => no_tsc_deadline_case,
        "hpet-off" => hpet_off_case,
        "pat" => pat_case,
        "input" => input_case,
        "virtio-blk" => virtio_blk_case,
        "nvme" => nvme_case,
        "ahci" => ahci_case,
        "ahci-poll" => ahci_poll_case,
        "usb-input" => usb_input_case,
        "usb-hub" => usb_hub_case,
        "cfs-ahci" => cfs_ahci_case,
        "net-arp" => net_arp_case,
        "net-stack" => net_stack_case,
        "net-tcp" => net_tcp_case,
        "net-http" => net_http_case,
        "kaslr" => kaslr_case,
        "negative" => negative_case,
        "sysfuzz" => sysfuzz_case,
        "shutdown" => shutdown_case,
        "cfs" => cfs_case,
        "cfs-full" => cfs_full_case,
        "cfs-rollback" => cfs_rollback_case,
        "fsstress" => fsstress_case,
        "cfs-shell" => cfs_shell_case,
        "cfs-net" => cfs_net_case,
        "shell" => shell_case,
        "power-init" => power_init_case,
        "smp" => smp_case,
        "smp-sched" => smp_sched_case,
        "r4-fpu" => r4_fpu_case,
        "r4-fpu-avx" => r4_fpu_avx_case,
        "r4-smp" => r4_smp_case,
        "r4-kill" => r4_kill_case,
        "r5" => r5_case,
        "r6-pipe" => r6_pipe_case,
        "thread-ret" => thread_ret_case,
        "stress" => stress_case,
        "soak" => soak_case,
        "trace" => trace_case,
        "crash" => crash_case,
        "bootprofile" => bootprofile_case,
        "hwinfo" => hwinfo_case,
        "bootopts" => bootopts_case,
        "quiet" => quiet_case,
        "nox2apic" => nox2apic_case,
        "nomsi" => nomsi_case,
        "console-fb" => console_fb_case,
        "splash" => splash_case,
        "splash-panic" => splash_panic_case,
        "splash-off" => splash_off_case,
        "splash-verbose" => splash_verbose_case,
        "splash-shell" => splash_shell_case,
        "logcat" => logcat_case,
        "product-boot" => product_boot_case,
        "product-persist" => product_persist_case,
        _ => return None,
    };
    Some(function)
}

/// Dispatch one qtest case by name.
fn run_case(case: &str) -> Result<(), String> {
    if case == "all" {
        let mut failures = Vec::new();
        let expected = expected_failures();
        for name in DEFAULT_CASES {
            match run_case_recorded(name, 1) {
                Ok(()) if expected.contains_key(*name) => failures.push(format!(
                    "case={name}: unexpectedly passed; remove it from tests/expected-fail.txt"
                )),
                Ok(()) => {}
                Err(error) if expected.contains_key(*name) => {
                    println!("qtest case '{name}' failed as expected: {error}");
                }
                Err(error) => failures.push(format!("case={name}: {error}")),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "qtest had {} failure(s):\n{}",
                failures.len(),
                failures.join("\n")
            ))
        }
    } else {
        run_case_recorded(case, 1)
    }
}

/// One recorded qtest run.
#[derive(Clone)]
struct CaseRecord {
    case: String,
    accelerator: String,
    cpu: String,
    smp: u32,
    iteration: usize,
    passed: bool,
    expected: bool,
    duration_ms: u64,
    detail: String,
}

/// Remember the accelerator/CPU/SMP of the most recent boot.
fn remember_context(accelerator: &str, cpu: &str, smp: u32) {
    if let Ok(mut guard) = QTEST_LAST_CONTEXT.lock() {
        *guard = Some((accelerator.to_string(), cpu.to_string(), smp));
    }
}

/// The most recent boot context, or the requested defaults.
fn last_context() -> (String, String, u32) {
    if let Some(context) = QTEST_LAST_CONTEXT
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
    {
        return context;
    }
    let accelerator = QTEST_ACCEL
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .unwrap_or_else(default_accel)
        .label()
        .to_string();
    let cpu = QTEST_CPU
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| "qemu64 (QEMU default)".to_string());
    (accelerator, cpu, QTEST_SMP.load(Ordering::Relaxed))
}

/// Run one case, record it for the report, and archive evidence on failure.
fn run_case_recorded(case: &str, iteration: usize) -> Result<(), String> {
    let Some(function) = case_function(case) else {
        return Err(format!("unknown qtest case `{case}`"));
    };
    let started = Instant::now();
    let result = function();
    let duration = started.elapsed();
    let (accelerator, cpu, smp) = last_context();
    let passed = result.is_ok();
    let expected = !passed && expected_failures().contains_key(case);
    let detail = result.as_ref().err().cloned().unwrap_or_else(String::new);
    if !passed {
        if let Err(error) = save_failure_artifacts(case, iteration, &detail) {
            eprintln!("qtest: could not save failure artifacts: {error}");
        }
    }
    if let Ok(mut records) = CASE_RECORDS.lock() {
        records.push(CaseRecord {
            case: case.to_string(),
            accelerator,
            cpu,
            smp,
            iteration,
            passed,
            expected,
            duration_ms: duration.as_millis().try_into().unwrap_or(u64::MAX),
            detail,
        });
    }
    result
}

/// Persist the QEMU command line next to the serial log for failure archives.
fn record_qemu_command(name: &str, command: &Command) {
    let path = root().join(format!("target/qtest-{name}.cmd"));
    let text = format!("{command:?}\n");
    if let Err(error) = fs::write(&path, text) {
        eprintln!("qtest: could not record QEMU command line: {error}");
    }
}

/// Copy the serial log, Hoofprint dump, and QEMU command line for a failure
/// into `target/qtest-failures/<case>-<timestamp>/`.
fn save_failure_artifacts(case: &str, iteration: usize, detail: &str) -> Result<(), String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = root().join(format!("target/qtest-failures/{case}-{stamp}"));
    fs::create_dir_all(&dir).map_err(|e| format!("create failure dir: {e}"))?;
    let target = root().join("target");
    let base = format!("qtest-{case}.log");
    let prefix = format!("qtest-{case}-");
    let mut serial = String::new();
    let mut commands = String::new();
    let mut copied = 0usize;
    if let Ok(entries) = fs::read_dir(&target) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let matches = name == base || name.starts_with(&prefix);
            if !matches {
                continue;
            }
            if let Err(error) = fs::copy(&path, dir.join(name)) {
                eprintln!("qtest: copy {name}: {error}");
                continue;
            }
            copied += 1;
            if name.ends_with(".log") {
                let text =
                    String::from_utf8_lossy(&fs::read(&path).unwrap_or_default()).into_owned();
                let _ = writeln!(serial, "===== {name} =====");
                serial.push_str(&text);
                serial.push('\n');
            } else if name.ends_with(".cmd") {
                let text =
                    String::from_utf8_lossy(&fs::read(&path).unwrap_or_default()).into_owned();
                let _ = writeln!(commands, "===== {name} =====");
                commands.push_str(&text);
                commands.push('\n');
            }
        }
    }
    fs::write(dir.join("serial.log"), &serial).map_err(|e| format!("write serial.log: {e}"))?;

    let mut hoofprint = String::new();
    for line in serial.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("hoofprint")
            || lower.contains("flight recorder")
            || line.contains("TRACE_")
        {
            let _ = writeln!(hoofprint, "{line}");
        }
    }
    if hoofprint.is_empty() {
        hoofprint.push_str("no Hoofprint output was present in the serial log\n");
    }
    fs::write(dir.join("hoofprint.txt"), hoofprint)
        .map_err(|e| format!("write hoofprint.txt: {e}"))?;

    if commands.is_empty() {
        commands.push_str("no QEMU command line was recorded for this case\n");
    }
    fs::write(dir.join("qemu-command.txt"), commands)
        .map_err(|e| format!("write qemu-command.txt: {e}"))?;

    let (accelerator, cpu, smp) = last_context();
    let summary = format!(
        "case: {case}\niteration: {iteration}\naccelerator: {accelerator}\ncpu: {cpu}\nsmp: {smp}\nfiles copied: {copied}\n\n{detail}\n"
    );
    fs::write(dir.join("failure.txt"), summary).map_err(|e| format!("write failure.txt: {e}"))?;
    if case == "splash" {
        // A splash failure is only useful with the actual frame, the golden it
        // was compared against, and where they differ. Those three files plus
        // a machine-readable summary make the diagnosis reproducible without
        // re-running QEMU.
        if let Err(error) = save_splash_diff_evidence(&dir) {
            eprintln!("qtest: could not save splash diff evidence: {error}");
        }
    }
    eprintln!("qtest: failure evidence saved to {}", dir.display());
    Ok(())
}

/// Write the actual frame, golden frame, amplified diff, and diff statistics
/// next to the serial log for a failed splash comparison.
///
/// The statistics intentionally separate "any different pixel" from "over
/// tolerance" so a small deterministic shift (anti-aliasing/rounding) can be
/// told apart from a fade or layout difference before touching either the
/// golden or the tolerance.
fn save_splash_diff_evidence(dir: &Path) -> Result<(), String> {
    let actual_path = dir.join("qtest-splash-before.ppm");
    let actual_bytes =
        fs::read(&actual_path).map_err(|e| format!("read {}: {e}", actual_path.display()))?;
    let golden_bytes = SPLASH_GOLDEN.to_vec();
    fs::write(dir.join("actual.ppm"), &actual_bytes)
        .map_err(|e| format!("write actual.ppm: {e}"))?;
    fs::write(dir.join("golden.ppm"), &golden_bytes)
        .map_err(|e| format!("write golden.ppm: {e}"))?;

    let actual = parse_ppm(&actual_bytes)?;
    let golden = parse_ppm(&golden_bytes)?;
    if (actual.width, actual.height) != (golden.width, golden.height) {
        return Err(format!(
            "actual {}x{} does not match golden {}x{}",
            actual.width, actual.height, golden.width, golden.height
        ));
    }

    const TOLERANCE: u8 = 3;
    const AMPLIFY: u8 = 16;
    let mut histogram = [0usize; 256];
    let mut rows: Vec<(u32, usize)> = Vec::new();
    let mut any = Bbox::default();
    let mut over = Bbox::default();
    let mut pixels_over = 0usize;
    let mut max_diff = 0u8;
    let mut amplified = Vec::with_capacity(actual.pixels.len() * 3);
    for y in 0..actual.height {
        let mut row_over = 0usize;
        for x in 0..actual.width {
            let actual_pixel = actual.pixel(x, y);
            let golden_pixel = golden.pixel(x, y);
            let diff = (0..3)
                .map(|channel| actual_pixel[channel].abs_diff(golden_pixel[channel]))
                .max()
                .unwrap_or(0);
            histogram[usize::from(diff)] += 1;
            max_diff = max_diff.max(diff);
            if diff != 0 {
                any.include(x, y);
            }
            if diff > TOLERANCE {
                over.include(x, y);
                pixels_over += 1;
                row_over += 1;
            }
            let value = diff.saturating_mul(AMPLIFY);
            amplified.extend_from_slice(&[value, value, value]);
        }
        if row_over != 0 {
            rows.push((y, row_over));
        }
    }

    write_png(
        dir.join("diff.png"),
        actual.width,
        actual.height,
        &amplified,
    )?;

    let mut json = String::new();
    let _ = writeln!(json, "{{");
    let _ = writeln!(json, "  \"width\": {},", actual.width);
    let _ = writeln!(json, "  \"height\": {},", actual.height);
    let _ = writeln!(json, "  \"tolerance\": {TOLERANCE},");
    let _ = writeln!(json, "  \"max_diff\": {max_diff},");
    let _ = writeln!(json, "  \"pixels_over_tolerance\": {pixels_over},");
    let _ = writeln!(
        json,
        "  \"pixels_different\": {},",
        histogram[1..].iter().sum::<usize>()
    );
    let _ = writeln!(json, "  \"bbox_different\": {},", any.json());
    let _ = writeln!(json, "  \"bbox_over_tolerance\": {},", over.json());
    let _ = write!(json, "  \"histogram\": [");
    let mut first = true;
    for (delta, count) in histogram.iter().enumerate() {
        if *count == 0 {
            continue;
        }
        if !first {
            json.push(',');
        }
        first = false;
        let _ = write!(json, "[{delta},{count}]");
    }
    let _ = writeln!(json, "],");
    let _ = write!(json, "  \"affected_rows\": [");
    for (index, (y, count)) in rows.iter().enumerate() {
        if index != 0 {
            json.push(',');
        }
        let _ = write!(json, "[{y},{count}]");
    }
    let _ = writeln!(json, "]");
    let _ = writeln!(json, "}}");
    fs::write(dir.join("stats.json"), json).map_err(|e| format!("write stats.json: {e}"))?;

    println!(
        "qtest: splash diff bbox={} over-bbox={} max={max_diff} over={pixels_over}",
        any.describe(),
        over.describe()
    );
    Ok(())
}

/// Inclusive pixel bounding box accumulated while scanning an image.
#[derive(Clone, Copy, Default)]
struct Bbox {
    min_x: Option<u32>,
    min_y: u32,
    max_x: u32,
    max_y: u32,
}

impl Bbox {
    fn include(&mut self, x: u32, y: u32) {
        match self.min_x {
            None => {
                self.min_x = Some(x);
                self.min_y = y;
                self.max_x = x;
                self.max_y = y;
            }
            Some(min_x) => {
                self.min_x = Some(min_x.min(x));
                self.min_y = self.min_y.min(y);
                self.max_x = self.max_x.max(x);
                self.max_y = self.max_y.max(y);
            }
        }
    }

    fn describe(&self) -> String {
        match self.min_x {
            Some(min_x) => format!("({min_x},{}),({},{})", self.min_y, self.max_x, self.max_y),
            None => "none".to_string(),
        }
    }

    fn json(&self) -> String {
        match self.min_x {
            Some(min_x) => format!(
                "{{\"min_x\":{min_x},\"min_y\":{},\"max_x\":{},\"max_y\":{}}}",
                self.min_y, self.max_x, self.max_y
            ),
            None => "null".to_string(),
        }
    }
}

/// Encode an RGB buffer as a PNG using stored (uncompressed) deflate blocks.
///
/// The diff is written by humans and tooling on the same machine, so a small
/// dependency-free encoder is preferable to adding an image crate (and a
/// transitive dependency tree) to `xtask`.
fn write_png(path: PathBuf, width: u32, height: u32, rgb: &[u8]) -> Result<(), String> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().map(|h| w * h * 3))
        .ok_or("image is too large")?;
    if rgb.len() != expected {
        return Err(format!(
            "PNG buffer has {} bytes, expected {expected}",
            rgb.len()
        ));
    }
    let row_bytes = usize::try_from(width).map_err(|_| "width does not fit")? * 3;
    let mut raw = Vec::with_capacity(expected + usize::try_from(height).unwrap_or(0));
    for row in rgb.chunks(row_bytes) {
        raw.push(0);
        raw.extend_from_slice(row);
    }

    let mut zlib = vec![0x78, 0x01];
    let mut offset = 0usize;
    while offset < raw.len() {
        let length = (raw.len() - offset).min(65_535);
        let final_block = offset + length == raw.len();
        zlib.push(u8::from(final_block));
        let length_u16 = length as u16;
        zlib.extend_from_slice(&length_u16.to_le_bytes());
        zlib.extend_from_slice(&(!length_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + length]);
        offset += length;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &header);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    fs::write(&path, png).map_err(|e| format!("write {}: {e}", path.display()))
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for chunk in data.chunks(5_552) {
        for byte in chunk {
            a = (a + u32::from(*byte)) % MOD;
            b = (b + a) % MOD;
        }
    }
    (b << 16) | a
}

/// Print the per-case pass table for a repeat run.
fn print_repeat_table(names: &[&str], repeat: usize) {
    let records = CASE_RECORDS
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let (accelerator, cpu, smp) = last_context();
    println!(
        "qtest repeat table ({repeat} iteration(s) per case, accelerator={accelerator} cpu={cpu} smp={smp})"
    );
    println!(
        "{:<18} {:>6} {:>6} {:>6} {:>8}",
        "case", "runs", "pass", "fail", "pass%"
    );
    let mut total_pass = 0usize;
    let mut total_runs = 0usize;
    for name in names {
        let mut runs = 0usize;
        let mut passed = 0usize;
        for record in records.iter().filter(|record| record.case == *name) {
            runs += 1;
            if record.passed {
                passed += 1;
            }
        }
        total_pass += passed;
        total_runs += runs;
        let rate = if runs == 0 {
            0.0
        } else {
            passed as f64 * 100.0 / runs as f64
        };
        println!(
            "{:<18} {:>6} {:>6} {:>6} {:>7.1}%",
            name,
            runs,
            passed,
            runs - passed,
            rate
        );
    }
    let rate = if total_runs == 0 {
        0.0
    } else {
        total_pass as f64 * 100.0 / total_runs as f64
    };
    println!(
        "{:<18} {:>6} {:>6} {:>6} {:>7.1}%",
        "TOTAL",
        total_runs,
        total_pass,
        total_runs - total_pass,
        rate
    );
}

/// Write `target/qtest-report.json` and `target/qtest-report.xml`.
fn write_qtest_reports() -> Result<(), String> {
    let records = CASE_RECORDS
        .lock()
        .map(|guard| guard.clone())
        .map_err(|_| "qtest record lock poisoned".to_string())?;
    if records.is_empty() {
        return Ok(());
    }
    let dir = root().join("target");
    fs::create_dir_all(&dir).map_err(|e| format!("create target dir: {e}"))?;
    let failures = records
        .iter()
        .filter(|record| !record.passed && !record.expected)
        .count();
    let expected_failures = records.iter().filter(|record| record.expected).count();
    let total_ms: u64 = records.iter().map(|record| record.duration_ms).sum();
    let generated = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let mut json = String::new();
    let _ = writeln!(json, "{{");
    let _ = writeln!(json, "  \"schema\": 1,");
    let _ = writeln!(json, "  \"generated_unix\": {generated},");
    let _ = writeln!(json, "  \"host_cpu\": {},", json_string(&host_cpu_model()));
    let _ = writeln!(
        json,
        "  \"qemu\": {},",
        json_string(&command_version("qemu-system-x86_64", &["--version"]))
    );
    let _ = writeln!(json, "  \"totals\": {{");
    let _ = writeln!(json, "    \"runs\": {},", records.len());
    let _ = writeln!(json, "    \"passed\": {},", records.len() - failures);
    let _ = writeln!(json, "    \"failed\": {failures},");
    let _ = writeln!(json, "    \"expected_failures\": {expected_failures},");
    let _ = writeln!(json, "    \"duration_ms\": {total_ms}");
    let _ = writeln!(json, "  }},");
    let _ = writeln!(json, "  \"cases\": [");
    for (index, record) in records.iter().enumerate() {
        let comma = if index + 1 == records.len() { "" } else { "," };
        let _ = writeln!(json, "    {{");
        let _ = writeln!(json, "      \"case\": {},", json_string(&record.case));
        let _ = writeln!(
            json,
            "      \"accelerator\": {},",
            json_string(&record.accelerator)
        );
        let _ = writeln!(json, "      \"cpu\": {},", json_string(&record.cpu));
        let _ = writeln!(json, "      \"smp\": {},", record.smp);
        let _ = writeln!(json, "      \"iteration\": {},", record.iteration);
        let _ = writeln!(json, "      \"passed\": {},", record.passed);
        let _ = writeln!(json, "      \"expected\": {},", record.expected);
        let _ = writeln!(json, "      \"duration_ms\": {},", record.duration_ms);
        let _ = writeln!(json, "      \"detail\": {}", json_string(&record.detail));
        let _ = writeln!(json, "    }}{comma}");
    }
    let _ = writeln!(json, "  ]");
    let _ = writeln!(json, "}}");

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        xml,
        "<testsuite name=\"centaur-os-qtest\" tests=\"{}\" failures=\"{}\" errors=\"0\" time=\"{:.3}\">",
        records.len(),
        failures,
        total_ms as f64 / 1000.0
    );
    for record in &records {
        let name = format!("{}[{}]", record.case, record.iteration);
        let _ = writeln!(
            xml,
            "  <testcase classname=\"qtest.{}[smp={}]\" name=\"{}\" time=\"{:.3}\">",
            xml_escape(&record.accelerator.to_ascii_lowercase()),
            record.smp,
            xml_escape(&name),
            record.duration_ms as f64 / 1000.0
        );
        if record.expected {
            let message = record.detail.lines().next().unwrap_or("expected failure");
            let _ = writeln!(
                xml,
                "    <skipped message=\"expected-fail: {}\"/>",
                xml_escape(message)
            );
        } else if !record.passed {
            let message = record.detail.lines().next().unwrap_or("failed");
            let _ = writeln!(
                xml,
                "    <failure message=\"{}\">{}</failure>",
                xml_escape(message),
                xml_escape(&record.detail)
            );
        }
        xml.push_str("  </testcase>\n");
    }
    xml.push_str("</testsuite>\n");

    fs::write(dir.join("qtest-report.json"), json)
        .map_err(|e| format!("write qtest-report.json: {e}"))?;
    fs::write(dir.join("qtest-report.xml"), xml)
        .map_err(|e| format!("write qtest-report.xml: {e}"))?;
    println!(
        "qtest: wrote target/qtest-report.json and target/qtest-report.xml ({} run(s), {failures} failure(s))",
        records.len()
    );
    Ok(())
}

/// Quote a string for JSON, including control characters.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

/// Escape text for an XML attribute or body.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Cases exercised by `qtest --matrix`.
///
/// The five-minute synchronous `sysfuzz`, the five-minute soak, and the long
/// SMP stress suite have dedicated single-case gates: repeating them six times
/// would add most of an hour without testing a different accelerator path.
/// Everything else must boot on every accelerator/CPU/SMP combination.
const MATRIX_CASES: &[&str] = &[
    "normal",
    "panic",
    "double-fault",
    "ro-page",
    "stack-overflow",
    "lockdep",
    "pat",
    "input",
    "virtio-blk",
    "nvme",
    "ahci",
    "ahci-poll",
    "usb-input",
    "usb-hub",
    "cfs-ahci",
    "net-arp",
    "net-stack",
    "net-tcp",
    "net-http",
    "kaslr",
    "negative",
    "shutdown",
    "cfs",
    "cfs-shell",
    "cfs-net",
    "shell",
    "power-init",
    "smp",
    "smp-sched",
    "trace",
    "crash",
    "bootprofile",
    "hwinfo",
    "bootopts",
    "quiet",
    "nox2apic",
    "nomsi",
    "console-fb",
];

/// `qtest --matrix`: `{tcg:qemu64, tcg:max, kvm:host} x -smp {1,4}`.
fn qtest_matrix() -> Result<(), String> {
    QTEST_MATRIX_ACTIVE.store(true, Ordering::Relaxed);
    let combinations = [
        (Accel::Tcg, "qemu64"),
        (Accel::Tcg, "max"),
        (Accel::Kvm, "host"),
    ];
    let mut failures = Vec::new();
    for smp in [1u32, 4] {
        for (accel, cpu) in combinations {
            if accel == Accel::Kvm && !kvm_usable() {
                println!("kvm skipped: /dev/kvm is unavailable (smp {smp})");
                continue;
            }
            println!(
                "xtask: matrix accelerator={} cpu={cpu} smp={smp}",
                accel.label()
            );
            if let Ok(mut guard) = QTEST_ACCEL.lock() {
                *guard = Some(accel);
            }
            if let Ok(mut guard) = QTEST_CPU.lock() {
                *guard = Some(cpu.to_string());
            }
            QTEST_SMP.store(smp, Ordering::Relaxed);
            QTEST_SMP_GIVEN.store(true, Ordering::Relaxed);
            for case in MATRIX_CASES {
                if let Err(error) = run_case(case) {
                    let line = format!(
                        "accelerator={} cpu={cpu} smp={smp} case={case}: {error}",
                        accel.label()
                    );
                    eprintln!("matrix failure: {line}");
                    failures.push(line);
                }
            }
        }
    }
    if failures.is_empty() {
        println!("qtest matrix passed: accelerator/CPU/SMP combinations all green");
        Ok(())
    } else {
        Err(format!(
            "qtest matrix had {} failure(s):\n{}",
            failures.len(),
            failures.join("\n")
        ))
    }
}

/// The normal boot case: the Phase 2-5 markers, the PCI table, and exit 33.
fn normal_case() -> Result<(), String> {
    INTERACTIVE_ISO.store(false, Ordering::Relaxed);
    POWEROFF_ISO.store(false, Ordering::Relaxed);
    run_qtest_case(
        "normal",
        &[],
        &[
            "QTEST: rng ok",
            "QTEST: int3 ok",
            "QTEST: divide-error caught",
            "QTEST: memory ok",
            "QTEST: frame allocator ok",
            "QTEST: page tables built",
            "QTEST: cr3 switched",
            "QTEST: limine tables unused",
            "QTEST: page api ok",
            "QTEST: stacks ok",
            "QTEST: heap ok",
            "QTEST: heap stress ok",
            "QTEST: address space ok",
            "QTEST: demand-zero ok",
            "QTEST: usercopy EFAULT",
            "QTEST: ticks ok",
            "QTEST: monotonic ok",
            "QTEST: scheduler ready",
            "QTEST: smp ok cpus=",
            "QTEST: thread switch ok",
            "QTEST: scheduler fairness ok",
            "QTEST: sleep ok",
            "QTEST: preempt ok",
            "QTEST: sync ok",
            "QTEST: pci ok devices=",
            "QTEST: s5 a=",
            "QTEST: ioapic count=1",
            "QTEST: hwinfo ok bytes=",
            "QTEST: rtc ok",
            "QTEST: input decode ok",
            "QTEST: process ok",
            "QTEST: lifecycle ok",
            "QTEST: cap ok",
            "QTEST: syscall ok",
            "QTEST: channel ok",
            "QTEST: channel transfer ok",
            "QTEST: channel close ok",
            "QTEST: signal ok",
            "QTEST: futex ok",
            "QTEST: ring ok",
            "QTEST: ring malformed ok",
            "QTEST: ring overflow ok",
            "QTEST: ring async ok",
            "QTEST: ring cancel ok",
            "QTEST: ring link ok",
            "QTEST: ring pending ok",
            "QTEST: ring teardown ok",
            "QTEST: ring register ok",
            "QTEST: ring sqpoll ok",
            "QTEST: ring ok produced=",
            "QTEST: wait_many ok",
            "QTEST: bench sync=",
            "QTEST: heap ok bytes=",
            "QTEST: async ok timers=3",
            "QTEST: policy refused app=denied",
            "QTEST: captest running name=hello",
            "QTEST: policy allowed app=hello",
            "QTEST: captest running name=optional",
            "QTEST: policy allowed app=optional",
            "QTEST: log service pid=",
            "QTEST: service crasher attempt=3",
            "QTEST: service crasher gave up after 3 attempts",
            "QTEST: utilities ok checks=",
            "QTEST: init exit",
            "QTEST: initramfs ok",
            "QTEST: vfs ok",
            "hello from userland",
            "QTEST: initramfs read ok bytes=20",
            "QTEST: ipc ok",
            "exited with status 0",
            "QTEST: boot ok",
        ],
        33,
    )
}

/// The panic case: the existing panic path and exit 35.
fn panic_case() -> Result<(), String> {
    run_qtest_case(
        "panic",
        &["qtest-panic"],
        &["PANIC: qtest panic-expected", "BACKTRACE:"],
        35,
    )
}

/// The double-fault case: corrupt RSP, run the #DF handler on IST1, and exit 37.
fn double_fault_case() -> Result<(), String> {
    run_qtest_case(
        "double-fault",
        &["qtest-double-fault"],
        &[
            "QTEST: double-fault triggering",
            "DOUBLE FAULT",
            "QTEST: double fault diagnostic",
        ],
        37,
    )
}

/// The read-only page case: write to `.rodata`, expect #PF error 0x3, exit 39.
fn ro_page_case() -> Result<(), String> {
    run_qtest_case(
        "ro-page",
        &["qtest-ro-page"],
        &["QTEST: ro page fault error=0x3"],
        39,
    )
}

/// The stack-overflow case: overflow a guarded kernel stack, exit 41.
fn stack_overflow_case() -> Result<(), String> {
    run_qtest_case(
        "stack-overflow",
        &["qtest-stack-overflow"],
        &[
            "QTEST: stack overflow triggering",
            "KERNEL STACK OVERFLOW",
            "QTEST: stack overflow",
        ],
        41,
    )
}

/// The lockdep case: deliberately invert two lock classes and exit 43.
fn lockdep_case() -> Result<(), String> {
    run_qtest_case(
        "lockdep",
        &["qtest-lockdep"],
        &["QTEST: lockdep probing", "QTEST: lockdep inversion caught"],
        43,
    )
}

/// The `-cpu max` case: exercises 1 GiB HHDM pages, x2APIC, SMEP, SMAP, and
/// the real STAC/CLAC usercopy path.
fn cpu_max_case() -> Result<(), String> {
    run_qtest_case_with_cpu(
        "cpu-max",
        &[],
        &[
            "QTEST: memory ok",
            "QTEST: page api ok",
            "QTEST: cr3 switched",
            "QTEST: address space ok",
            "QTEST: demand-zero ok",
            "QTEST: usercopy EFAULT",
            "QTEST: boot ok",
        ],
        33,
        Some("max"),
    )
}

/// The xAPIC fallback: hide x2APIC so the MMIO local-APIC path runs.
fn xapic_case() -> Result<(), String> {
    run_qtest_case_with_cpu(
        "xapic",
        &[],
        &[
            "QTEST: apic xapic",
            "QTEST: pci ok devices=",
            "QTEST: boot ok",
        ],
        33,
        Some("qemu64,-x2apic"),
    )
}

/// The invariant-TSC path: expose `invtsc` and require CPUID to be trusted.
fn invtsc_case() -> Result<(), String> {
    run_qtest_case_with_cpu(
        "invtsc",
        &[],
        &[
            "QTEST: tsc invariant",
            "QTEST: timer deadline",
            "QTEST: boot ok",
        ],
        33,
        Some("max,invtsc=on"),
    )
}

/// The non-invariant fallback: `invtsc` hidden, still using TSC-deadline.
fn no_invtsc_case() -> Result<(), String> {
    run_qtest_case_with_cpu(
        "no-invtsc",
        &[],
        &[
            "QTEST: tsc not invariant",
            "QTEST: timer deadline",
            "QTEST: boot ok",
        ],
        33,
        Some("max,-invtsc"),
    )
}

/// The periodic-LAPIC fallback: hide TSC-deadline from `-cpu max`.
fn no_tsc_deadline_case() -> Result<(), String> {
    run_qtest_case_with_cpu(
        "no-tsc-deadline",
        &[],
        &["QTEST: timer periodic", "QTEST: boot ok"],
        33,
        Some("max,-tsc-deadline"),
    )
}

/// The PIT calibration fallback: the q35 machine exposes no HPET.
fn hpet_off_case() -> Result<(), String> {
    run_qtest_full(
        "hpet-off",
        &[],
        &["QTEST: hpet absent", "QTEST: boot ok"],
        33,
        None,
        &["-machine".to_string(), "q35,hpet=off".to_string()],
        true,
        None,
        60,
    )
}

/// The PAT regression case: prove `IA32_PAT` holds only architectural memory
/// types. The old value (0x...020406) raises #GP on KVM before this marker.
fn pat_case() -> Result<(), String> {
    run_qtest_case(
        "pat",
        &["qtest-pat"],
        &["QTEST: pat ok value=0x100070406"],
        65,
    )
}

/// Inject keys through the QEMU monitor and expect the decoded events.
fn input_case() -> Result<(), String> {
    let sequence = b"sendkey a\nsendkey b\nsendkey shift-c\nsendkey left\n";
    run_qtest_full(
        "input",
        &["qtest-input"],
        &["QTEST: input ready", "QTEST: input ok keys=4"],
        45,
        None,
        &[],
        true,
        Some(("QTEST: input ready", sequence)),
        60,
    )
}

/// Write, read back, and verify 1000 random sectors on a virtio-blk disk.
fn virtio_blk_case() -> Result<(), String> {
    let disk = root().join("target/qtest-virtio.img");
    create_disk(&disk, 8)?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=d0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=d0".to_string(),
    ];
    run_qtest_full(
        "virtio-blk",
        &["qtest-virtio-blk"],
        &[
            "QTEST: virtio-blk ready",
            "QTEST: virtio-blk ok sectors=1000",
        ],
        47,
        None,
        &extra,
        true,
        None,
        180,
    )
}

/// Exercise the NVMe controller with interrupt-driven I/O.
fn nvme_case() -> Result<(), String> {
    let disk = root().join("target/qtest-nvme.img");
    create_disk(&disk, 8)?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=n0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "nvme,drive=n0,serial=centaur0001".to_string(),
    ];
    run_qtest_full(
        "nvme",
        &["qtest-nvme"],
        &["QTEST: nvme ready", "QTEST: nvme ok sectors=64"],
        49,
        None,
        &extra,
        true,
        None,
        120,
    )
}

/// Exercise the AHCI driver against an explicit ICH9 AHCI controller.
///
/// q35 already contains an AHCI function; a second controller is added with
/// `-device ich9-ahci` and the disk is attached to its port 0. The driver must
/// skip the empty built-in controller and bind the one with a drive.
fn ahci_case() -> Result<(), String> {
    let disk = root().join("target/qtest-ahci.img");
    create_disk(&disk, 8)?;
    let extra = vec![
        "-device".to_string(),
        "ich9-ahci,id=ahci1".to_string(),
        "-drive".to_string(),
        format!("if=none,id=ah0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "ide-hd,bus=ahci1.0,drive=ah0".to_string(),
    ];
    run_qtest_full(
        "ahci",
        &["qtest-ahci"],
        &["QTEST: ahci ready blocks=", "QTEST: ahci ok sectors=1000"],
        67,
        None,
        &extra,
        true,
        None,
        240,
    )
}

/// The same AHCI workload with MSI compiled out, exercising polling.
fn ahci_poll_case() -> Result<(), String> {
    let disk = root().join("target/qtest-ahci-poll.img");
    create_disk(&disk, 8)?;
    let extra = vec![
        "-device".to_string(),
        "ich9-ahci,id=ahci1".to_string(),
        "-drive".to_string(),
        format!("if=none,id=ahp0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "ide-hd,bus=ahci1.0,drive=ahp0".to_string(),
    ];
    run_qtest_full(
        "ahci-poll",
        &["qtest-ahci-poll"],
        &["QTEST: ahci ready blocks=", "QTEST: ahci ok sectors=1000"],
        67,
        None,
        &extra,
        true,
        None,
        240,
    )
}

/// Enumerate a USB keyboard and mouse on xHCI, then inject keys and motion.
fn usb_input_case() -> Result<(), String> {
    let sequence = b"sendkey a\nsendkey b\nsendkey shift-c\nsendkey left\nmouse_move 5 -3\n";
    let extra = vec![
        "-machine".to_string(),
        "q35,i8042=off".to_string(),
        "-device".to_string(),
        "qemu-xhci,id=xhci0".to_string(),
        "-device".to_string(),
        "usb-kbd,bus=xhci0.0".to_string(),
        "-device".to_string(),
        "usb-mouse,bus=xhci0.0".to_string(),
    ];
    run_qtest_full(
        "usb-input",
        &["qtest-usb-input"],
        &["QTEST: usb ready", "QTEST: usb input ok keys="],
        69,
        None,
        &extra,
        true,
        Some(("QTEST: usb ready", sequence)),
        120,
    )
}

/// Enumerate a keyboard behind one level of USB hub.
fn usb_hub_case() -> Result<(), String> {
    let sequence = b"sendkey a\nsendkey b\n";
    let extra = vec![
        "-machine".to_string(),
        "q35,i8042=off".to_string(),
        "-device".to_string(),
        "qemu-xhci,id=xhci0".to_string(),
        "-device".to_string(),
        "usb-hub,bus=xhci0.0,port=3".to_string(),
        "-device".to_string(),
        "usb-kbd,bus=xhci0.0,port=3.1".to_string(),
    ];
    run_qtest_full(
        "usb-hub",
        &["qtest-usb-hub"],
        &["QTEST: usb ready", "QTEST: usb hub ok keys="],
        71,
        None,
        &extra,
        true,
        Some(("QTEST: usb ready", sequence)),
        120,
    )
}

/// Mount CentaurFS from the AHCI disk (`root=ahci`).
fn cfs_ahci_case() -> Result<(), String> {
    let disk = root().join("target/qtest-cfs-ahci.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "16".to_string(),
    ])?;
    // The explicit controller stays empty; the disk is on the built-in q35
    // controller, so the empty controller is skipped during probe.
    let extra = vec![
        "-device".to_string(),
        "ich9-ahci,id=ahci1".to_string(),
        "-drive".to_string(),
        format!("if=none,id=ahcfs,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "ide-hd,bus=ide.0,drive=ahcfs".to_string(),
    ];
    AHCI_ROOT_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "cfs-ahci",
        &[],
        &["QTEST: centaurfs mounted", "QTEST: boot ok"],
        33,
        None,
        &extra,
        true,
        None,
        300,
    );
    AHCI_ROOT_ISO.store(false, Ordering::Relaxed);
    result
}

/// Boot twice on the same CentaurFS image and exercise persistence/rollback.
fn cfs_case() -> Result<(), String> {
    let disk = root().join("target/qtest-cfs.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "16".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=cfs0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=cfs0".to_string(),
    ];
    run_qtest_full(
        "cfs-boot1",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: persist data=original",
            "QTEST: snapshot base created",
            "QTEST: persist wrote modified",
            "QTEST: boot ok",
        ],
        33,
        None,
        &extra,
        true,
        None,
        180,
    )?;
    run_qtest_full(
        "cfs-boot2",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: persist data=modified",
            "QTEST: rollback data=original",
            "QTEST: boot ok",
        ],
        33,
        None,
        &extra,
        true,
        None,
        180,
    )?;
    Ok(())
}

/// Host loopback port that the guest's `fetch` test targets.
///
/// A fresh ephemeral port per case avoids `EADDRINUSE` from a previous test
/// server whose accepted connection is still in `TIME_WAIT`.
static NET_FETCH_PORT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(8090);

/// The `10.0.2.2:PORT` target written to `/etc/nettest`.
fn nettest_target() -> String {
    format!("10.0.2.2:{}", NET_FETCH_PORT.load(Ordering::Relaxed))
}

/// A one-page HTTP server with a drop guard.
///
/// Binding port zero gives every case its own port, so a leftover accepted
/// connection cannot collide with the next case. `Drop` stops the accept loop
/// and joins the thread before the port is reused by the caller.
struct HostHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl HostHttpServer {
    fn start(body: &'static [u8]) -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind host test server: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("host test server address: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("host test server nonblocking: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        // A hanging client must not pin the accept loop forever;
                        // the drop guard joins this thread.
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut request = [0u8; 1024];
                        let _ = stream.read(&mut request);
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            port,
            stop,
            join: Some(join),
        })
    }
}

impl Drop for HostHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Run the shell/utilities/async/fsstress suite on a CentaurFS root.
fn cfs_full_case() -> Result<(), String> {
    let disk = root().join("target/qtest-cfs-full.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "48".to_string(),
        "--full".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=cfsfull0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=cfsfull0".to_string(),
    ];
    run_qtest_full(
        "cfs-full",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: cfs init done",
            "QTEST: utilities ok checks=",
            "QTEST: async ok timers=3",
            "QTEST: fsstress ok threads=8",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        None,
        300,
    )
}

/// Boot the rollback Limine entry by default and require the restored state.
fn cfs_rollback_case() -> Result<(), String> {
    let disk = root().join("target/qtest-cfs-rollback.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "16".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=cfsroll0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=cfsroll0".to_string(),
    ];
    run_qtest_full(
        "cfs-rollback-boot1",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: snapshot base created",
            "QTEST: persist wrote modified",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        None,
        180,
    )?;
    ROLLBACK_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "cfs-rollback-boot2",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: cfs rollback base",
            "QTEST: persist data=original",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        None,
        180,
    );
    ROLLBACK_ISO.store(false, Ordering::Relaxed);
    result
}

/// Interactive shell pipeline on a CentaurFS root.
fn cfs_shell_case() -> Result<(), String> {
    let disk = root().join("target/qtest-cfs-shell.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "32".to_string(),
        "--full".to_string(),
        "--interactive".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=cfsshell0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=cfsshell0".to_string(),
    ];
    let commands = sendkeys("ls | where size > 1kb | sort-by name\n");
    run_qtest_full(
        "cfs-shell",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: shell ready",
            "QTEST: shell pipeline ok rows=",
            "big.log",
            "wide.dat",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        Some(("QTEST: shell ready", commands.as_slice())),
        300,
    )
}

/// Network tools (ifconfig/ping/fetch) on a CentaurFS root.
fn cfs_net_case() -> Result<(), String> {
    let host_server = HostHttpServer::start(b"cfs-net-hello\n")?;
    NET_FETCH_PORT.store(u32::from(host_server.port), Ordering::Relaxed);
    let disk = root().join("target/qtest-cfs-net.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "32".to_string(),
        "--full".to_string(),
        "--net".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=cfsnet1,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=cfsnet1".to_string(),
        "-netdev".to_string(),
        "user,id=cfsnet0,hostfwd=tcp::8080-:80".to_string(),
        "-device".to_string(),
        "virtio-net-pci,netdev=cfsnet0".to_string(),
    ];
    run_qtest_full(
        "cfs-net",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: nettest tool=ifconfig status=0",
            "QTEST: nettest tool=ping status=0",
            "QTEST: nettest tool=fetch status=0",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        None,
        300,
    )
}

/// Five-minute, eight-thread fsstress soak on a CentaurFS root.
fn fsstress_case() -> Result<(), String> {
    let disk = root().join("target/qtest-fsstress.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "64".to_string(),
        "--full".to_string(),
        "--fsstress-seconds".to_string(),
        "300".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=fsstress0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=fsstress0".to_string(),
    ];
    run_qtest_full(
        "fsstress",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: fsstress ok threads=8",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        None,
        420,
    )
}

/// Drive the interactive shell with injected keys.
fn shell_case() -> Result<(), String> {
    INTERACTIVE_ISO.store(true, Ordering::Relaxed);
    POWEROFF_ISO.store(false, Ordering::Relaxed);
    let commands = sendkeys("ls | where size > 1kb | sort-by name\n");
    let result = run_qtest_full(
        "shell",
        &[],
        &[
            "QTEST: shell ready",
            "QTEST: shell pipeline ok rows=2",
            "big.log",
            "wide.dat",
            "QTEST: utilities ok",
            "QTEST: init exit",
        ],
        33,
        None,
        &[],
        true,
        Some(("QTEST: shell ready", commands.as_slice())),
        300,
    );
    INTERACTIVE_ISO.store(false, Ordering::Relaxed);
    result
}

/// Boot with the requested CPU count and require every CPU to report online.
fn smp_case() -> Result<(), String> {
    let cpus = QTEST_SMP.load(Ordering::Relaxed);
    let marker = format!("QTEST: smp ok cpus={cpus}");
    run_qtest_full(
        "smp",
        &[],
        &[
            "QTEST: memory ok",
            "QTEST: cr3 switched",
            &marker,
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        180,
    )
}

/// R4.1: x87/SSE interleaving on four CPUs.
fn r4_fpu_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    R4FPU_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "r4-fpu",
        &[],
        &[
            "QTEST: fpu x87 ok",
            "QTEST: fpu sse ok",
            "QTEST: fpu interleaved ok",
            "QTEST: fpu avx skipped",
            "QTEST: r4 init etc/r4fpu status=0",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        300,
    );
    R4FPU_ISO.store(false, Ordering::Relaxed);
    result
}

/// R4.1: AVX state survives interleaved context switches (`-cpu max`).
fn r4_fpu_avx_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    R4FPU_AVX_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "r4-fpu-avx",
        &[],
        &[
            "QTEST: fpu x87 ok",
            "QTEST: fpu sse ok",
            "QTEST: fpu avx ok",
            "QTEST: r4 init etc/r4fpu-avx status=0",
            "QTEST: boot ok",
        ],
        33,
        Some("max"),
        &[],
        true,
        None,
        300,
    );
    R4FPU_AVX_ISO.store(false, Ordering::Relaxed);
    result
}

/// R4.2: four user threads, futex mutex, and targeted TLB shootdown.
fn r4_smp_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    R4SMP_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "r4-smp",
        &["qtest-r4"],
        &[
            "QTEST: r4smp counter ok",
            "QTEST: r4smp tlb fault",
            "QTEST: r4smp tlb ok",
            "QTEST: r4smp remap ok",
            "QTEST: r4 init etc/r4smp status=0",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        420,
    );
    R4SMP_ISO.store(false, Ordering::Relaxed);
    result
}

/// R4.3: thread limit, kill of spinning/blocked threads, 10k spawn/kill baseline.
fn r4_kill_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    R4KILL_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "r4-kill",
        &[],
        &[
            "QTEST: r4kill threads count=",
            "QTEST: r4kill spin ok",
            "QTEST: r4kill chan ok",
            "QTEST: r4kill baseline cycles=10000",
            "QTEST: r4 init etc/r4kill status=0",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        900,
    );
    R4KILL_ISO.store(false, Ordering::Relaxed);
    result
}

/// R5: subtree caps, revocation, scoped spawn, and scoped network access.
fn r5_case() -> Result<(), String> {
    R5_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "r5",
        &[],
        &[
            "QTEST: r5 caps ok=true",
            "QTEST: r5 revoke ok=true",
            "QTEST: r5 spawn ok=true",
            "QTEST: r5 net",
            "QTEST: r5 init caps status=0",
            "QTEST: r5 init revoke status=0",
            "QTEST: r5 init spawn status=0",
            "QTEST: r5 init net status=0",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        420,
    );
    R5_ISO.store(false, Ordering::Relaxed);
    result
}

/// R6.1: pipes carry raw bytes and typed frames, with EOF and EPIPE.
fn r6_pipe_case() -> Result<(), String> {
    R6PIPE_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "r6-pipe",
        &[],
        &[
            "QTEST: r6 pipe ok",
            "QTEST: r6 pipe status=0",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        300,
    );
    R6PIPE_ISO.store(false, Ordering::Relaxed);
    result
}

/// Regression: a user thread entry that returns exits cleanly instead of
/// faulting at address zero.
fn thread_ret_case() -> Result<(), String> {
    THREADRET_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "thread-ret",
        &[],
        &[
            "QTEST: threadret start",
            "QTEST: thread return ok",
            "QTEST: threadret status=0",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        180,
    );
    THREADRET_ISO.store(false, Ordering::Relaxed);
    result
}

/// Exercise per-CPU run queues, affinity, IPIs, and TLB shootdown.
fn smp_sched_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    let cpus = QTEST_SMP.load(Ordering::Relaxed);
    let smp_marker = format!("QTEST: smp ok cpus={cpus}");
    let sched_marker = if cpus < 2 {
        format!("QTEST: smp sched skipped cpus={cpus}")
    } else {
        "QTEST: smp sched ok".to_string()
    };
    run_qtest_full(
        "smp-sched",
        &["qtest-smp-sched"],
        &[
            "QTEST: memory ok",
            &smp_marker,
            &sched_marker,
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        300,
    )
}

/// Run the full SMP stress suite on the requested CPU count.
fn stress_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    let cpus = QTEST_SMP.load(Ordering::Relaxed);
    let marker = format!("QTEST: stress ok cpus={cpus}");
    run_qtest_full(
        "stress",
        &["qtest-stress"],
        &[
            "QTEST: smp ok cpus=",
            "STRESS: start",
            &marker,
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        420,
    )
}

/// Five-minute soak: same image, repeated until the kernel's deadline.
fn soak_case() -> Result<(), String> {
    if !QTEST_SMP_GIVEN.load(Ordering::Relaxed) {
        QTEST_SMP.store(4, Ordering::Relaxed);
    }
    run_qtest_full(
        "soak",
        &["qtest-soak"],
        &[
            "QTEST: smp ok cpus=",
            "QTEST: soak ok seconds=300",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        420,
    )
}

/// `soak [--smp N]` — run the five-minute soak case.
fn soak(args: &[String]) -> Result<(), String> {
    let mut qtest_args: Vec<String> = vec!["--case".to_string(), "soak".to_string()];
    qtest_args.extend_from_slice(args);
    qtest(&qtest_args)
}

/// Let init perform the orderly shutdown path and power off.
fn power_init_case() -> Result<(), String> {
    INTERACTIVE_ISO.store(false, Ordering::Relaxed);
    POWEROFF_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "power-init",
        &[],
        &["QTEST: init shutdown ok"],
        0,
        None,
        &[],
        true,
        None,
        300,
    );
    POWEROFF_ISO.store(false, Ordering::Relaxed);
    result
}

/// One line typed into the product shell and a substring expected in the
/// output before the next prompt.
struct ProductStep {
    command: &'static str,
    expect: &'static str,
}

/// Serial state maintained by the product-session reader thread.
struct ProductSerial {
    text: String,
    prompts: usize,
    first_prompt: Option<Instant>,
}

/// Product cases run on KVM and TCG unless the caller forced one accelerator.
fn product_accels() -> Result<Vec<Accel>, String> {
    if let Some(accel) = QTEST_ACCEL.lock().ok().and_then(|guard| *guard) {
        if accel == Accel::Kvm && !kvm_usable() {
            return Err("product qtest requested KVM but /dev/kvm is unavailable".to_string());
        }
        return Ok(vec![accel]);
    }
    let mut accels = Vec::new();
    if kvm_usable() {
        accels.push(Accel::Kvm);
    }
    accels.push(Accel::Tcg);
    Ok(accels)
}

/// Build the product ISO before a product case. An explicit `--iso` is used as
/// supplied; otherwise the product profile is rebuilt without test features.
fn ensure_product_iso() -> Result<(), String> {
    if QTEST_ISO
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .is_some()
    {
        return Ok(());
    }
    iso(&[])
}

/// Boot the product image, wait for the fixed prompt, inject commands through
/// the QEMU monitor, then issue `shutdown` and require QEMU exit 0.
///
/// Returns the full serial log and the host-side time from QEMU spawn to the
/// first prompt.
fn run_product_session(
    name: &str,
    accel: Accel,
    steps: &[ProductStep],
    disk: Option<&Path>,
    timeout_secs: u64,
) -> Result<(String, Duration), String> {
    let timeout_secs = capped_timeout(timeout_secs);
    let cpu = QTEST_CPU.lock().ok().and_then(|guard| guard.clone());
    let cpu_label = cpu
        .clone()
        .unwrap_or_else(|| "qemu64 (QEMU default)".to_string());
    let smp = QTEST_SMP.load(Ordering::Relaxed);
    remember_context(accel.label(), &cpu_label, smp);
    step(&format!(
        "qtest case '{name}' (headless UEFI, {}, cpu {cpu_label})",
        accel.label()
    ));

    let socket = root().join(format!("target/qtest-{name}.mon"));
    let _ = fs::remove_file(&socket);
    let monitor_arg = format!("unix:{},server,nowait", socket.display());
    let config = RunConfig {
        bios: false,
        headless: true,
        gdb: false,
        memory_mb: 512,
        smp,
        accel,
        cpu,
    };
    let mut cmd = qemu_command(&config, Some(&monitor_arg))?;
    if let Some(disk) = disk {
        cmd.arg("-drive")
            .arg(format!(
                "if=none,id=product0,format=raw,file={}",
                disk.display()
            ))
            .arg("-device")
            .arg("virtio-blk-pci,drive=product0");
    }
    record_qemu_command(name, &cmd);
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .stdin(Stdio::null());

    let log = root().join("target").join(format!("qtest-{name}.log"));
    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create log dir: {e}"))?;
    }
    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn product QEMU: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "product QEMU has no serial pipe".to_string())?;
    let state = Arc::new(Mutex::new(ProductSerial {
        text: String::new(),
        prompts: 0,
        first_prompt: None,
    }));
    let reader_state = Arc::clone(&state);
    let reader_log = log.clone();
    let reader = thread::spawn(move || {
        let Ok(mut file) = fs::File::create(&reader_log) else {
            return;
        };
        let mut stdout = stdout;
        let mut buffer = [0u8; 4096];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let _ = file.write_all(&buffer[..count]);
                    let chunk = String::from_utf8_lossy(&buffer[..count]);
                    if let Ok(mut state) = reader_state.lock() {
                        state.text.push_str(&chunk);
                        let prompts = state.text.matches(PRODUCT_PROMPT).count();
                        state.prompts = prompts;
                        if state.first_prompt.is_none() && prompts > 0 {
                            state.first_prompt = Some(Instant::now());
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    let deadline = started + Duration::from_secs(timeout_secs);
    wait_product_prompts(&state, 1, &mut child, deadline, name)?;
    let first_prompt = state
        .lock()
        .ok()
        .and_then(|state| state.first_prompt)
        .ok_or_else(|| format!("product case '{name}': first prompt timestamp missing"))?;
    let time_to_prompt = first_prompt.saturating_duration_since(started);

    let mut monitor = connect_monitor(&socket, deadline, name)?;
    for step in steps {
        let (offset, prompts) = state
            .lock()
            .map(|state| (state.text.len(), state.prompts))
            .map_err(|_| format!("product case '{name}': serial state lock poisoned"))?;
        monitor
            .write_all(&sendkeys(&format!("{}\n", step.command)))
            .map_err(|e| format!("inject `{}`: {e}", step.command))?;
        monitor.flush().map_err(|e| format!("flush monitor: {e}"))?;
        wait_product_prompts(&state, prompts + 1, &mut child, deadline, name)?;
        if !step.expect.is_empty() {
            let text = state
                .lock()
                .map(|state| state.text.clone())
                .map_err(|_| format!("product case '{name}': serial state lock poisoned"))?;
            let new_output = text.get(offset..).unwrap_or("");
            if !new_output.contains(step.expect) {
                return Err(format!(
                    "product case '{name}': `{}` output did not contain `{}`:\n{}",
                    step.command, step.expect, new_output
                ));
            }
        }
    }

    monitor
        .write_all(&sendkeys("shutdown\n"))
        .map_err(|e| format!("inject shutdown: {e}"))?;
    monitor
        .flush()
        .map_err(|e| format!("flush shutdown: {e}"))?;
    let status = wait_product_exit(&mut child, deadline, name)?;
    let _ = fs::remove_file(&socket);
    let _ = reader.join();

    if status.code() != Some(0) {
        let text = state
            .lock()
            .map(|state| state.text.clone())
            .unwrap_or_default();
        return Err(format!(
            "product case '{name}': expected ACPI power-off exit 0, got {status}\n{}",
            tail(&text, 4000)
        ));
    }
    let text = state
        .lock()
        .map(|state| state.text.clone())
        .map_err(|_| format!("product case '{name}': serial state lock poisoned"))?;
    Ok((text, time_to_prompt))
}

fn wait_product_prompts(
    state: &Arc<Mutex<ProductSerial>>,
    target: usize,
    child: &mut std::process::Child,
    deadline: Instant,
    name: &str,
) -> Result<(), String> {
    loop {
        if let Ok(state) = state.lock() {
            if state.prompts >= target {
                return Ok(());
            }
        }
        if let Some(status) = child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            let text = state
                .lock()
                .map(|state| state.text.clone())
                .unwrap_or_default();
            return Err(format!(
                "product case '{name}': QEMU exited early with {status}\n{}",
                tail(&text, 4000)
            ));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "product case '{name}': timed out waiting for prompt"
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_product_exit(
    child: &mut std::process::Child,
    deadline: Instant,
    name: &str,
) -> Result<std::process::ExitStatus, String> {
    loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "product case '{name}': timed out waiting for ACPI power-off"
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn tail(text: &str, limit: usize) -> &str {
    let start = text.len().saturating_sub(limit);
    text.get(start..).unwrap_or(text)
}

/// Boot the product image, run a few shell commands, and power off.
fn product_boot_case() -> Result<(), String> {
    ensure_product_iso()?;
    for accel in product_accels()? {
        let steps = [
            ProductStep {
                command: "uname",
                expect: "CentaurOS",
            },
            ProductStep {
                command: "ls",
                expect: "bin",
            },
            ProductStep {
                command: "hwinfo",
                expect: "CentaurOS hardware report",
            },
            ProductStep {
                command: "echo hi | wc",
                expect: "words",
            },
        ];
        let (log, time_to_prompt) = run_product_session(
            &format!("product-boot-{}", accel.label().to_ascii_lowercase()),
            accel,
            &steps,
            None,
            180,
        )?;
        println!(
            "product-boot: accelerator={} cpu={} time_to_prompt_ms={}",
            accel.label(),
            QTEST_CPU
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
                .unwrap_or_else(|| "qemu64 (QEMU default)".to_string()),
            time_to_prompt.as_millis(),
        );
        if !log.contains(PRODUCT_PROMPT) {
            return Err("product-boot: prompt disappeared from the serial log".to_string());
        }
    }
    println!("qtest case 'product-boot' passed: product ISO, no test markers");
    Ok(())
}

/// Create a file on a product CentaurFS disk, shut down, boot again, and read
/// the file back.
fn product_persist_case() -> Result<(), String> {
    ensure_product_iso()?;
    for accel in product_accels()? {
        let disk = root().join(format!(
            "target/product-persist-{}.img",
            accel.label().to_ascii_lowercase()
        ));
        let _ = fs::remove_file(&disk);
        mkdisk(&[
            "--product".to_string(),
            "--path".to_string(),
            disk.display().to_string(),
            "--size-mb".to_string(),
            "64".to_string(),
        ])?;
        let write_steps = [ProductStep {
            command: "echo persisted > persist.txt",
            expect: "",
        }];
        let (_, write_prompt) = run_product_session(
            &format!(
                "product-persist-write-{}",
                accel.label().to_ascii_lowercase()
            ),
            accel,
            &write_steps,
            Some(&disk),
            240,
        )?;
        let read_steps = [ProductStep {
            command: "cat persist.txt",
            expect: "persisted",
        }];
        let (_, read_prompt) = run_product_session(
            &format!(
                "product-persist-read-{}",
                accel.label().to_ascii_lowercase()
            ),
            accel,
            &read_steps,
            Some(&disk),
            240,
        )?;
        println!(
            "product-persist: accelerator={} first_prompt_ms={} second_prompt_ms={}",
            accel.label(),
            write_prompt.as_millis(),
            read_prompt.as_millis(),
        );
    }
    println!("qtest case 'product-persist' passed: file survived shutdown and reboot");
    Ok(())
}

/// Translate text into QEMU monitor `sendkey` commands.
fn sendkeys(text: &str) -> Vec<u8> {
    let mut commands = Vec::new();
    for character in text.chars() {
        let name = match character {
            ' ' => "spc".to_string(),
            '|' => "shift-backslash".to_string(),
            '>' => "shift-dot".to_string(),
            '<' => "shift-comma".to_string(),
            '-' => "minus".to_string(),
            '/' => "slash".to_string(),
            '.' => "dot".to_string(),
            '\n' => "ret".to_string(),
            other => other.to_string(),
        };
        commands.extend_from_slice(format!("sendkey {name}\n").as_bytes());
    }
    commands
}

/// Power off through ACPI and expect QEMU to exit with status 0.
/// MG 11.1: boot with QEMU user networking and resolve the gateway with ARP.
fn net_arp_case() -> Result<(), String> {
    let extra = vec![
        "-netdev".to_string(),
        "user,id=n0".to_string(),
        "-device".to_string(),
        "virtio-net-pci,netdev=n0".to_string(),
    ];
    run_qtest_full(
        "net-arp",
        &["qtest-net-arp"],
        &[
            "QTEST: virtio-net ready mac=",
            "QTEST: arp requesting 10.0.2.2",
            "QTEST: net arp ok ip=10.0.2.2",
        ],
        51,
        None,
        &extra,
        true,
        None,
        180,
    )
}

/// MG 11.2: DHCP, ICMP ping, and DNS under QEMU user networking.
///
/// DNS is served by this process on `127.0.0.1:5353`. QEMU user networking
/// maps `10.0.2.2` to the host loopback, so the guest resolver is pointed at
/// `10.0.2.2:5353` and no query ever leaves the machine.
fn net_stack_case() -> Result<(), String> {
    let extra = vec![
        "-netdev".to_string(),
        "user,id=n0".to_string(),
        "-device".to_string(),
        "virtio-net-pci,netdev=n0".to_string(),
    ];
    let dns = TestDnsServer::start()?;
    let result = run_qtest_full(
        "net-stack",
        &["qtest-net-stack"],
        &[
            "QTEST: virtio-net ready mac=",
            "QTEST: dhcp ok ip=10.0.2.15",
            "QTEST: ping ok dst=10.0.2.2",
            "QTEST: dns ok name=centaur.test ip=192.0.2.10",
            "QTEST: net stack ok",
        ],
        53,
        None,
        &extra,
        true,
        None,
        240,
    );
    result?;
    let served = dns.queries();
    if served == 0 {
        return Err("net-stack: the guest never queried the hermetic DNS server".to_string());
    }
    println!("net-stack: hermetic DNS served {served} query(ies) on 127.0.0.1:{TEST_DNS_PORT}");
    Ok(())
}

/// Port the host-side test resolver listens on.
const TEST_DNS_PORT: u16 = 5353;

/// The fixed `.test` zone served by [`TestDnsServer`].
///
/// RFC 6761 reserves `.test`, so these names can never resolve on the public
/// internet; a test that accidentally used a real resolver would fail rather
/// than silently pass.
const TEST_DNS_ZONE: &[(&str, [u8; 4])] = &[
    ("centaur.test", [192, 0, 2, 10]),
    ("www.centaur.test", [192, 0, 2, 11]),
    ("dns.centaur.test", [192, 0, 2, 12]),
];

/// A tiny UDP DNS server bound to host loopback for the duration of a test.
struct TestDnsServer {
    stop: Arc<AtomicBool>,
    queries: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestDnsServer {
    /// Bind `127.0.0.1:5353` and answer A queries from [`TEST_DNS_ZONE`].
    fn start() -> Result<Self, String> {
        let socket = UdpSocket::bind(("127.0.0.1", TEST_DNS_PORT))
            .map_err(|e| format!("bind test DNS server on 127.0.0.1:{TEST_DNS_PORT}: {e}"))?;
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .map_err(|e| format!("configure test DNS server timeout: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let queries = Arc::new(AtomicUsize::new(0));
        let thread_stop = Arc::clone(&stop);
        let thread_queries = Arc::clone(&queries);
        let handle = thread::spawn(move || {
            let mut buffer = [0u8; 512];
            while !thread_stop.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buffer) {
                    Ok((length, peer)) => {
                        let Some(response) = test_dns_reply(&buffer[..length]) else {
                            continue;
                        };
                        thread_queries.fetch_add(1, Ordering::Relaxed);
                        if let Err(error) = socket.send_to(&response, peer) {
                            eprintln!("test-dns: send to {peer}: {error}");
                        }
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(error) => {
                        eprintln!("test-dns: receive: {error}");
                        break;
                    }
                }
            }
        });
        Ok(Self {
            stop,
            queries,
            handle: Some(handle),
        })
    }

    /// Number of queries answered so far.
    fn queries(&self) -> usize {
        self.queries.load(Ordering::Relaxed)
    }
}

impl Drop for TestDnsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Build a DNS response for one query, or `None` when the packet is not a
/// single well-formed question. Unknown names get NXDOMAIN.
fn test_dns_reply(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    if u16::from_be_bytes([query[4], query[5]]) != 1 {
        return None;
    }
    let mut cursor = 12;
    let mut name = String::new();
    loop {
        let length = usize::from(*query.get(cursor)?);
        cursor += 1;
        if length == 0 {
            break;
        }
        // Compression pointers are only legal in responses; reject them here
        // so the parser cannot be made to loop.
        if length & 0xC0 != 0 {
            return None;
        }
        let label = query.get(cursor..cursor.checked_add(length)?)?;
        let label = core::str::from_utf8(label).ok()?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(label);
        cursor += length;
    }
    let question_end = cursor.checked_add(4)?;
    query.get(cursor..question_end)?;
    let address = TEST_DNS_ZONE
        .iter()
        .find(|(zone_name, _)| zone_name.eq_ignore_ascii_case(&name))
        .map(|(_, address)| *address);

    let mut response = Vec::with_capacity(question_end + 16);
    response.extend_from_slice(&query[0..2]);
    let flags: u16 = match address {
        Some(_) => 0x8180, // response, recursion available, no error
        None => 0x8183,    // response, recursion available, NXDOMAIN
    };
    response.extend_from_slice(&flags.to_be_bytes());
    response.extend_from_slice(&1u16.to_be_bytes());
    response.extend_from_slice(&(if address.is_some() { 1u16 } else { 0u16 }).to_be_bytes());
    response.extend_from_slice(&0u16.to_be_bytes());
    response.extend_from_slice(&0u16.to_be_bytes());
    response.extend_from_slice(&query[12..question_end]);
    if let Some(address) = address {
        response.extend_from_slice(&[0xC0, 0x0C]); // pointer to the question name
        response.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
        response.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
        response.extend_from_slice(&60u32.to_be_bytes()); // TTL
        response.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH
        response.extend_from_slice(&address);
    }
    Some(response)
}

/// MG 11.3: 10 MiB in-kernel TCP loopback with checksums, no NIC.
fn net_tcp_case() -> Result<(), String> {
    run_qtest_full(
        "net-tcp",
        &["qtest-net-tcp"],
        &[
            "QTEST: tcp loopback ok bytes=10485760",
            "checksums=0",
            "QTEST: boot ok",
        ],
        55,
        None,
        &[],
        true,
        None,
        300,
    )
}

/// MG 11.4: hostfwd serves chttpd, and fetch pulls a page from a host server.
fn net_http_case() -> Result<(), String> {
    NETTEST_ISO.store(true, Ordering::Relaxed);
    let result = net_http_case_inner();
    NETTEST_ISO.store(false, Ordering::Relaxed);
    result
}

fn net_http_case_inner() -> Result<(), String> {
    let accel = QTEST_ACCEL
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .unwrap_or_else(default_accel);
    let cpu = QTEST_CPU.lock().ok().and_then(|guard| guard.clone());
    let cpu_label = cpu
        .clone()
        .unwrap_or_else(|| "qemu64 (QEMU default)".to_string());
    step(&format!(
        "qtest case 'net-http' (headless UEFI, {}, cpu {cpu_label})",
        accel.label()
    ));
    // The guest fetches from this host-side server through slirp. Start it
    // before building the ISO so `/etc/nettest` carries the chosen port.
    let host_server = HostHttpServer::start(b"host-server-hello\n")?;
    NET_FETCH_PORT.store(u32::from(host_server.port), Ordering::Relaxed);
    // This case builds the ISO directly instead of going through
    // `run_qtest_full`, so it does not get `qtest-checkpoints`. Keep the
    // splash off explicitly: qtest output must never depend on it.
    set_cmdline(Some("splash=off"));
    let build = iso_test(&[]);
    set_cmdline(None);
    build?;

    let config = RunConfig {
        bios: false,
        headless: true,
        gdb: false,
        memory_mb: 512,
        smp: QTEST_SMP.load(Ordering::Relaxed),
        accel,
        cpu,
    };
    remember_context(accel.label(), &cpu_label, config.smp);
    let mut cmd = qemu_command(&config, None)?;
    cmd.arg("-device")
        .arg("isa-debug-exit,iobase=0xf4,iosize=0x04")
        .arg("-netdev")
        .arg("user,id=n0,hostfwd=tcp::8080-:80")
        .arg("-device")
        .arg("virtio-net-pci,netdev=n0");
    record_qemu_command("net-http", &cmd);
    let log = root().join("target/qtest-net-http.log");
    let log_file = fs::File::create(&log).map_err(|e| format!("create log: {e}"))?;
    let mut child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn QEMU: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(240);

    // Wait until the guest has configured its interface, then poll the
    // forwarded port. The guest keeps PID 1 alive briefly after its own
    // nettest so a KVM-fast exit cannot close chttpd before this request.
    wait_for_marker(&log, "QTEST: ifconfig ok", deadline, "net-http")?;
    let mut page = String::new();
    let mut fetched = false;
    while Instant::now() < deadline {
        match TcpStream::connect("127.0.0.1:8080") {
            Ok(mut client) => {
                let _ = client.set_read_timeout(Some(Duration::from_millis(500)));
                if client
                    .write_all(b"GET / HTTP/1.1\r\nHost: centaur\r\nConnection: close\r\n\r\n")
                    .is_ok()
                {
                    let mut body = String::new();
                    let _ = client.read_to_string(&mut body);
                    if body.contains("CentaurOS") && body.contains("Uptime") {
                        page = body;
                        fetched = true;
                        break;
                    }
                    page = body;
                }
            }
            Err(error) => {
                page = format!("connect to guest chttpd: {error}");
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    if !fetched {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "chttpd page content mismatch after retries:\n{page}"
        ));
    }
    println!("net-http: chttpd page {} bytes, content ok", page.len());

    wait_for_marker(&log, "QTEST: chttpd ready", deadline, "net-http")?;

    let status = loop {
        match child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("net-http timed out".to_string());
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    };
    let output = fs::read_to_string(&log).map_err(|e| format!("read log: {e}"))?;
    for marker in [
        "QTEST: ifconfig ok",
        "QTEST: ping ok",
        "QTEST: fetch ok status=200",
        "QTEST: net capability handle=",
    ] {
        if !output.contains(marker) {
            return Err(format!("net-http: marker '{marker}' missing:\n{output}"));
        }
    }
    if status.code() != Some(33) {
        return Err(format!(
            "net-http: expected exit 33, got {status}\n{output}"
        ));
    }
    println!(
        "qtest case 'net-http' passed: accelerator={} cpu={} chttpd + fetch + ping + ifconfig",
        accel.label(),
        cpu_label
    );
    Ok(())
}

/// Boot the same KASLR-report ISO twice and require different kernel bases.
fn kaslr_case() -> Result<(), String> {
    let mut bases = Vec::new();
    for attempt in 1..=2 {
        let name = format!("kaslr-{attempt}");
        run_qtest_full(
            &name,
            &["qtest-kaslr"],
            &["QTEST: kaslr base="],
            57,
            None,
            &[],
            true,
            None,
            90,
        )?;
        let log = fs::read_to_string(root().join(format!("target/qtest-{name}.log")))
            .map_err(|e| format!("read kaslr log: {e}"))?;
        let base = log
            .split("QTEST: kaslr base=")
            .nth(1)
            .and_then(|rest| rest.split(['\r', '\n', ' ', '\u{1b}']).next())
            .filter(|value| value.starts_with("0x"))
            .ok_or_else(|| format!("kaslr log {name} has no base"))?
            .to_string();
        bases.push(base);
    }
    if bases[0] == bases[1] {
        return Err(format!(
            "KASLR did not vary the kernel base across boots: {}",
            bases[0]
        ));
    }
    println!(
        "qtest case 'kaslr' passed: kernel base differed ({} vs {})",
        bases[0], bases[1]
    );
    Ok(())
}

/// The kernel-hardening negative gate. Every probe must fault; run it on
/// `-cpu max` so SMEP and SMAP exist.
fn negative_case() -> Result<(), String> {
    run_qtest_full(
        "negative",
        &["qtest-negative"],
        &[
            "QTEST: negative rodata write fault",
            "QTEST: negative smap read fault",
            "QTEST: negative smep execute fault",
            "QTEST: negative heap execute fault",
            "QTEST: negative user kernel access fault",
            "QTEST: negative user stack guard fault",
            "QTEST: negative ok",
        ],
        59,
        Some("max"),
        &[],
        true,
        None,
        180,
    )
}

/// Run the userland syscall fuzzer for five minutes.
fn sysfuzz_case() -> Result<(), String> {
    SYSFUZZ_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "sysfuzz",
        &[],
        &[
            "QTEST: sysfuzz seed=",
            "QTEST: sysfuzz ok",
            "QTEST: boot ok",
        ],
        33,
        None,
        &[],
        true,
        None,
        650,
    );
    SYSFUZZ_ISO.store(false, Ordering::Relaxed);
    result
}

fn shutdown_case() -> Result<(), String> {
    run_qtest_full(
        "shutdown",
        &["qtest-shutdown"],
        &["QTEST: shutdown ok"],
        0,
        None,
        &[],
        false,
        None,
        60,
    )
}

/// Exercise the Hoofprint tool suite and validate the Chrome JSON on the host.
fn trace_case() -> Result<(), String> {
    TRACETEST_ISO.store(true, Ordering::Relaxed);
    let result = run_qtest_full(
        "trace",
        &[],
        &[
            "QTEST: trace capability handle=",
            "QTEST: trace suite passed=4/4",
            "HOOFPRINT_TRACE_BEGIN",
            "HOOFPRINT_TRACE_END",
            "HOOFPRINT_TOP_BEGIN",
            "HOOFPRINT_TOP_END",
            "CHROME_TRACE_BEGIN",
            "CHROME_TRACE_END",
            "QTEST: init exit",
        ],
        33,
        None,
        &[],
        true,
        None,
        180,
    );
    TRACETEST_ISO.store(false, Ordering::Relaxed);
    result?;
    let log = fs::read_to_string(root().join("target/qtest-trace.log"))
        .map_err(|e| format!("read trace log: {e}"))?;
    let json = extract_between(&log, "CHROME_TRACE_BEGIN", "CHROME_TRACE_END")
        .ok_or("trace: Chrome JSON markers missing")?;
    let json = decode_chrome_hex(json)?;
    let events = validate_chrome_json(&json)?;
    println!("qtest case 'trace' validated Chrome schema for {events} events");
    Ok(())
}

/// Reassemble the hex-encoded Chrome document.
fn decode_chrome_hex(region: &str) -> Result<String, String> {
    let mut bytes = Vec::new();
    let mut found = false;
    for line in region.lines() {
        let Some(start) = line.find("CHROME_HEX ") else {
            continue;
        };
        found = true;
        let payload = &line[start + "CHROME_HEX ".len()..];
        let mut high: Option<u8> = None;
        for byte in payload.bytes() {
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => break,
            };
            match high.take() {
                Some(value) => bytes.push(value << 4 | digit),
                None => high = Some(digit),
            }
        }
        if high.is_some() {
            return Err("chrome hex chunk has an odd nibble".to_string());
        }
    }
    if !found {
        return Err("trace: no CHROME_HEX chunks".to_string());
    }
    String::from_utf8(bytes).map_err(|_| "trace: Chrome JSON is not UTF-8".to_string())
}

/// Extract the text between two marker lines.
fn extract_between<'a>(text: &'a str, begin: &str, end: &str) -> Option<&'a str> {
    let start = text.find(begin)? + begin.len();
    let rest = &text[start..];
    let end_index = rest.find(end)?;
    Some(rest[..end_index].trim())
}

/// A deliberately small schema check for the Chrome trace document.
///
/// The strict parser lives in `centaur-trace`'s unit tests. This host-side
/// check proves the bytes that actually crossed the kernel/user boundary have
/// the shape Perfetto needs: balanced JSON, a `traceEvents` array, and the
/// required fields on every instant event.
fn validate_chrome_json(text: &str) -> Result<usize, String> {
    let text = text.trim();
    if !text.starts_with('{') || !text.ends_with('}') {
        return Err("chrome JSON is not a single object".to_string());
    }
    let mut depth = 0i64;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth < 0 {
                    return Err("chrome JSON closes before it opens".to_string());
                }
            }
            _ => {}
        }
    }
    if depth != 0 || in_string {
        return Err("chrome JSON is unbalanced".to_string());
    }
    if !text.contains("\"traceEvents\":[") {
        return Err("chrome JSON has no traceEvents array".to_string());
    }
    let events = text.matches("\"ph\":\"i\"").count();
    if events == 0 {
        return Err("chrome JSON has no instant events".to_string());
    }
    for (needle, label) in [
        ("\"cat\":\"hoofprint\"", "cat"),
        ("\"s\":\"t\"", "scope"),
        ("\"pid\":0", "pid"),
        ("\"args\":{\"a\":", "args"),
        ("\"traceEvents\":[", "traceEvents"),
    ] {
        let count = text.matches(needle).count();
        let expected = if label == "traceEvents" { 1 } else { events };
        if count != expected {
            return Err(format!(
                "chrome JSON field {label}: expected {expected}, found {count}"
            ));
        }
    }
    if !text.contains("\"ts\":") || !text.contains("\"tid\":") {
        return Err("chrome JSON lacks ts/tid".to_string());
    }
    Ok(events)
}

/// Boot once into a panic with tracing on, then reboot the same disk and read
/// the crash record through the `crashlog` tool.
fn crash_case() -> Result<(), String> {
    let disk = root().join("target/qtest-crash.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "16".to_string(),
    ])?;
    let extra = vec![
        "-drive".to_string(),
        format!("if=none,id=crash0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "virtio-blk-pci,drive=crash0".to_string(),
    ];
    run_qtest_full(
        "crash-boot1",
        &["qtest-crash"],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: crash panic",
            "HOOFPRINT: last events (flight recorder)",
            "PANIC: qtest crash panic",
        ],
        35,
        None,
        &extra,
        true,
        None,
        180,
    )?;
    run_qtest_full(
        "crash-boot2",
        &[],
        &[
            "QTEST: centaurfs mounted",
            "QTEST: crash record present",
            "QTEST: crashlog process status=0",
            "CHIRONCRASH",
            "panic=qtest crash panic",
            "name=panic",
            "QTEST: init exit",
        ],
        33,
        None,
        &extra,
        true,
        None,
        180,
    )?;
    Ok(())
}

/// Boot with Hoofprint on for the whole boot and print the event-count top ten.
/// Run one boot with an overridden command line.
#[allow(clippy::too_many_arguments)] // mirrors run_qtest_full
fn run_cmdline_case(
    name: &str,
    cmdline: &str,
    features: &[&str],
    markers: &[&str],
    expected_exit: i32,
    extra_args: &[String],
    inject: Option<(&str, &[u8])>,
    timeout_secs: u64,
) -> Result<(), String> {
    set_cmdline(Some(cmdline));
    let result = run_qtest_full(
        name,
        features,
        markers,
        expected_exit,
        None,
        extra_args,
        true,
        inject,
        timeout_secs,
    );
    set_cmdline(None);
    result
}

/// Run the `hwinfo` utility from the interactive shell.
fn hwinfo_case() -> Result<(), String> {
    INTERACTIVE_ISO.store(true, Ordering::Relaxed);
    let commands = sendkeys("hwinfo\n");
    let result = run_qtest_full(
        "hwinfo",
        &[],
        &[
            "QTEST: shell ready",
            "CentaurOS hardware report",
            "cpu:",
            "memory:",
            "acpi:",
            "pci:",
            "storage:",
            "usb:",
            "input:",
            "QTEST: init exit",
        ],
        33,
        None,
        &[],
        true,
        Some(("QTEST: shell ready", commands.as_slice())),
        300,
    );
    INTERACTIVE_ISO.store(false, Ordering::Relaxed);
    result
}

/// `splash=off` leaves the text console visible from the first frame.
fn splash_off_case() -> Result<(), String> {
    run_cmdline_case(
        "splash-off",
        "splash=off",
        &[],
        &["QTEST: option splash=off", "QTEST: boot ok"],
        33,
        &[],
        None,
        120,
    )
}

/// `splash=verbose` is the explicit "show me the text" policy.
fn splash_verbose_case() -> Result<(), String> {
    run_cmdline_case(
        "splash-verbose",
        "splash=verbose",
        &[],
        &["QTEST: option splash=verbose", "QTEST: boot ok"],
        33,
        &[],
        None,
        120,
    )
}

/// Boot with the splash on and let the interactive shell trigger the handoff.
fn splash_shell_case() -> Result<(), String> {
    INTERACTIVE_ISO.store(true, Ordering::Relaxed);
    let commands = sendkeys("exit\n");
    set_cmdline(Some("splash=on"));
    let result = run_qtest_full(
        "splash-shell",
        &[],
        &[
            "QTEST: splash first-frame",
            "QTEST: shell ready",
            "QTEST: splash handoff",
            "QTEST: init exit",
        ],
        33,
        None,
        &[],
        true,
        Some(("QTEST: shell ready", commands.as_slice())),
        300,
    );
    set_cmdline(None);
    INTERACTIVE_ISO.store(false, Ordering::Relaxed);
    result
}

/// Run `logcat` in the shell and check that it printed the kernel ring header.
fn logcat_case() -> Result<(), String> {
    INTERACTIVE_ISO.store(true, Ordering::Relaxed);
    let commands = sendkeys("logcat\n");
    let result = run_qtest_full(
        "logcat",
        &[],
        &[
            "QTEST: shell ready",
            "logcat: kernel log ring",
            "CentaurOS / Chiron kernel booting",
            "QTEST: init exit",
        ],
        33,
        None,
        &[],
        true,
        Some(("QTEST: shell ready", commands.as_slice())),
        300,
    );
    INTERACTIVE_ISO.store(false, Ordering::Relaxed);
    result
}

/// Parse and apply the documented flags in one boot.
fn bootopts_case() -> Result<(), String> {
    run_cmdline_case(
        "bootopts",
        "console=both nomsi noapic nox2apic mitigations=off debug",
        &[],
        &[
            "QTEST: option nomsi",
            "QTEST: option noapic",
            "QTEST: option nox2apic",
            "QTEST: option mitigations=off",
            "QTEST: loglevel debug",
            "QTEST: apic xapic",
            "QTEST: boot ok",
        ],
        33,
        &[],
        None,
        120,
    )
}

/// `quiet` raises the log level to warnings.
fn quiet_case() -> Result<(), String> {
    run_cmdline_case(
        "quiet",
        "quiet",
        &[],
        &[
            "QTEST: option console=both quiet=true debug=false fb_log=false",
            "QTEST: loglevel warn",
            "QTEST: boot ok",
        ],
        33,
        &[],
        None,
        120,
    )
}

/// `nox2apic` forces the memory-mapped local APIC.
fn nox2apic_case() -> Result<(), String> {
    run_cmdline_case(
        "nox2apic",
        "nox2apic",
        &[],
        &[
            "QTEST: option nox2apic",
            "QTEST: apic xapic",
            "QTEST: boot ok",
        ],
        33,
        &[],
        None,
        120,
    )
}

/// `nomsi` forces the AHCI polling completion path.
fn nomsi_case() -> Result<(), String> {
    let disk = root().join("target/qtest-nomsi.img");
    create_disk(&disk, 8)?;
    let extra = vec![
        "-device".to_string(),
        "ich9-ahci,id=ahci1".to_string(),
        "-drive".to_string(),
        format!("if=none,id=nmsi0,format=raw,file={}", disk.display()),
        "-device".to_string(),
        "ide-hd,bus=ahci1.0,drive=nmsi0".to_string(),
    ];
    run_cmdline_case(
        "nomsi",
        "nomsi",
        &["qtest-ahci"],
        &[
            "QTEST: option nomsi",
            "QTEST: ahci ready blocks=",
            "irq=legacy INTx",
            "QTEST: ahci ok sectors=1000",
        ],
        67,
        &extra,
        None,
        240,
    )
}

/// `console=fb fb-log` disables serial and uses the 2x photo palette.
fn console_fb_case() -> Result<(), String> {
    run_cmdline_case(
        "console-fb",
        "console=fb fb-log",
        &[],
        &[],
        33,
        &[],
        None,
        120,
    )
}

fn bootprofile_case() -> Result<(), String> {
    run_qtest_case(
        "bootprofile",
        &["qtest-bootprofile"],
        &["BOOTPROFILE: hoofprint top events", "BOOTPROFILE: done"],
        63,
    )
}

/// The 1024x768 golden scene rendered by `centaur-gfx` itself.
const SPLASH_GOLDEN: &[u8] =
    include_bytes!("../../crates/centaur-gfx/tests/fixtures/splash-1024x768.ppm");

/// One decoded PPM screen dump.
struct Ppm {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 3]>,
}

impl Ppm {
    fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let index = (y as usize) * (self.width as usize) + x as usize;
        self.pixels[index]
    }
}

fn parse_ppm(bytes: &[u8]) -> Result<Ppm, String> {
    fn token<'a>(bytes: &'a [u8], index: &mut usize) -> Result<&'a [u8], String> {
        loop {
            while *index < bytes.len() && bytes[*index].is_ascii_whitespace() {
                *index += 1;
            }
            if bytes.get(*index) == Some(&b'#') {
                while *index < bytes.len() && bytes[*index] != b'\n' {
                    *index += 1;
                }
                continue;
            }
            break;
        }
        let start = *index;
        while *index < bytes.len() && !bytes[*index].is_ascii_whitespace() {
            *index += 1;
        }
        if start == *index {
            return Err("truncated PPM token".to_string());
        }
        Ok(&bytes[start..*index])
    }

    let mut index = 0usize;
    if token(bytes, &mut index)? != b"P6" {
        return Err("screen dump is not a binary PPM (P6)".to_string());
    }
    let width: u32 = core::str::from_utf8(token(bytes, &mut index)?)
        .map_err(|_| "PPM width is not ASCII")?
        .parse()
        .map_err(|_| "PPM width is not a number")?;
    let height: u32 = core::str::from_utf8(token(bytes, &mut index)?)
        .map_err(|_| "PPM height is not ASCII")?
        .parse()
        .map_err(|_| "PPM height is not a number")?;
    let maxval: u32 = core::str::from_utf8(token(bytes, &mut index)?)
        .map_err(|_| "PPM maxval is not ASCII")?
        .parse()
        .map_err(|_| "PPM maxval is not a number")?;
    if maxval != 255 {
        return Err(format!("PPM maxval {maxval} is not 255"));
    }
    // Exactly one whitespace byte follows the maxval token.
    if index >= bytes.len() {
        return Err("PPM has no pixel data".to_string());
    }
    index += 1;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or("PPM dimensions overflow")?;
    let body = &bytes[index..];
    if body.len() != expected {
        return Err(format!(
            "PPM body is {} bytes, expected {expected}",
            body.len()
        ));
    }
    let pixels = body
        .as_chunks::<3>()
        .0
        .iter()
        .map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    Ok(Ppm {
        width,
        height,
        pixels,
    })
}

fn brightness(pixel: [u8; 3]) -> u32 {
    (u32::from(pixel[0]) * 3 + u32::from(pixel[1]) * 6 + u32::from(pixel[2])) / 10
}

fn close(pixel: [u8; 3], expected: centaur_gfx::Rgb, tolerance: i32) -> bool {
    (i32::from(pixel[0]) - i32::from(expected.r)).abs() <= tolerance
        && (i32::from(pixel[1]) - i32::from(expected.g)).abs() <= tolerance
        && (i32::from(pixel[2]) - i32::from(expected.b)).abs() <= tolerance
}

fn wait_for_screendump(path: &Path, deadline: Instant, case: &str) -> Result<Ppm, String> {
    let mut last = u64::MAX;
    let mut stable = 0u32;
    loop {
        if let Ok(metadata) = fs::metadata(path) {
            let length = metadata.len();
            if length != 0 {
                if length == last {
                    stable += 1;
                    if stable >= 2 {
                        break;
                    }
                } else {
                    last = length;
                    stable = 0;
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "qtest case '{case}': screen dump {} never appeared",
                path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let bytes = fs::read(path).map_err(|e| format!("read screen dump: {e}"))?;
    parse_ppm(&bytes)
}

fn drain_monitor(monitor: &mut UnixStream) {
    let mut buffer = [0u8; 4096];
    let _ = monitor.set_read_timeout(Some(Duration::from_millis(200)));
    while let Ok(count) = monitor.read(&mut buffer) {
        if count == 0 {
            break;
        }
    }
}

fn monitor_command(monitor: &mut UnixStream, command: &str) -> Result<(), String> {
    monitor
        .write_all(command.as_bytes())
        .map_err(|e| format!("write monitor command: {e}"))?;
    monitor
        .write_all(b"\n")
        .map_err(|e| format!("write monitor newline: {e}"))?;
    monitor
        .flush()
        .map_err(|e| format!("flush monitor command: {e}"))?;
    let _ = monitor.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buffer = [0u8; 4096];
    let mut text = String::new();
    loop {
        match monitor.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                text.push_str(&String::from_utf8_lossy(&buffer[..count]));
                if text.contains("(qemu)") {
                    break;
                }
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(error) => return Err(format!("read monitor response: {error}")),
        }
    }
    if text.contains("Error")
        || text.contains("unknown command")
        || text.contains("could not")
        || text.contains("Could not")
    {
        return Err(format!("monitor rejected `{command}`: {text}"));
    }
    Ok(())
}

fn verify_splash_scene(image: &Ppm) -> Result<(), String> {
    if (image.width, image.height) != (1024, 768) {
        return Err(format!(
            "splash ran at {}x{}, expected 1024x768",
            image.width, image.height
        ));
    }
    let top = image.pixel(4, 4);
    let bottom = image.pixel(4, image.height - 4);
    if !close(top, centaur_gfx::scene::background_at(image.height, 4), 4) {
        return Err(format!(
            "top background is {top:?}, not the configured navy"
        ));
    }
    if !close(
        bottom,
        centaur_gfx::scene::background_at(image.height, image.height - 4),
        4,
    ) {
        return Err(format!(
            "bottom background is {bottom:?}, not the configured navy"
        ));
    }

    let layout =
        centaur_gfx::scene::layout(1024, 768, 320, 320, 1).map_err(|e| e.message().to_string())?;
    let mark = layout.mark;
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    let mut min_y = u32::MAX;
    let mut max_y = 0u32;
    let mut count = 0u32;
    for y in mark.y.max(0) as u32..(mark.y + mark.height as i32).min(image.height as i32) as u32 {
        let background = centaur_gfx::scene::background_at(image.height, y);
        for x in mark.x.max(0) as u32..(mark.x + mark.width as i32).min(image.width as i32) as u32 {
            let pixel = image.pixel(x, y);
            if brightness(pixel) > brightness([background.r, background.g, background.b]) + 30 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                count += 1;
            }
        }
    }
    if count < 10_000 {
        return Err(format!("splash mark has only {count} bright pixels"));
    }
    let center_x = (min_x + max_x) as i32 / 2;
    let center_y = (min_y + max_y) as i32 / 2;
    let expected_x = 1024 / 2;
    let expected_y = 768 / 2;
    if (center_x - expected_x).abs() > 2 || (center_y - expected_y).abs() > 2 {
        return Err(format!(
            "splash mark centre ({center_x},{center_y}) is not within 2 px of ({expected_x},{expected_y})"
        ));
    }

    let golden = parse_ppm(SPLASH_GOLDEN)?;
    if (golden.width, golden.height) != (image.width, image.height) {
        return Err("splash golden has the wrong dimensions".to_string());
    }
    let mut over = 0usize;
    let mut max_diff = 0u8;
    for (actual, expected) in image.pixels.iter().zip(&golden.pixels) {
        let diff = (0..3)
            .map(|channel| actual[channel].abs_diff(expected[channel]))
            .max()
            .unwrap_or(0);
        max_diff = max_diff.max(diff);
        if diff > 3 {
            over += 1;
        }
    }
    if max_diff > 8 || over * 200 > image.pixels.len() {
        return Err(format!(
            "splash golden diff failed: max={max_diff}, pixels over tolerance={over}"
        ));
    }
    println!("splash: mark pixels={count} centre=({center_x},{center_y}) golden_max_diff={max_diff} over={over}");
    Ok(())
}

fn verify_console_after_handoff(image: &Ppm) -> Result<(), String> {
    if (image.width, image.height) != (1024, 768) {
        return Err("handoff screen dump has the wrong size".to_string());
    }
    let layout =
        centaur_gfx::scene::layout(1024, 768, 320, 320, 1).map_err(|e| e.message().to_string())?;
    let mark = layout.mark;
    let mut bright = 0u32;
    for y in mark.y as u32..(mark.y + mark.height as i32) as u32 {
        for x in mark.x as u32..(mark.x + mark.width as i32) as u32 {
            if brightness(image.pixel(x, y)) > 20 {
                bright += 1;
            }
        }
    }
    if bright > 64 {
        return Err(format!(
            "handoff screen still has {bright} bright splash pixels"
        ));
    }
    // The centre of the screen is far away from the first console line.
    for y in 350..418 {
        for x in 480..544 {
            if brightness(image.pixel(x, y)) > 8 {
                return Err(format!(
                    "handoff screen is not clear at ({x},{y}): {:?}",
                    image.pixel(x, y)
                ));
            }
        }
    }
    Ok(())
}

fn verify_panic_scene(image: &Ppm) -> Result<(), String> {
    if (image.width, image.height) != (1024, 768) {
        return Err("panic screen dump has the wrong size".to_string());
    }
    let layout =
        centaur_gfx::scene::layout(1024, 768, 320, 320, 1).map_err(|e| e.message().to_string())?;
    let mark = layout.mark;
    let mut bright = 0u32;
    for y in mark.y as u32..(mark.y + mark.height as i32) as u32 {
        for x in mark.x as u32..(mark.x + mark.width as i32) as u32 {
            if brightness(image.pixel(x, y)) > 40 {
                bright += 1;
            }
        }
    }
    if bright > 500 {
        return Err(format!(
            "panic screen still has {bright} bright splash pixels"
        ));
    }
    let red = [0x2A, 0x00, 0x00];
    let mut red_pixels = 0usize;
    for pixel in &image.pixels {
        if close(*pixel, centaur_gfx::Rgb::new(red[0], red[1], red[2]), 6) {
            red_pixels += 1;
        }
    }
    if red_pixels < image.pixels.len() / 4 {
        return Err(format!(
            "panic backdrop is not red enough: {red_pixels} red pixels"
        ));
    }
    Ok(())
}

fn splash_screenshot_case(panic: bool) -> Result<(), String> {
    let name = if panic { "splash-panic" } else { "splash" };
    let features: &[&str] = if panic {
        &["qtest-splash-panic"]
    } else {
        &["qtest-splash"]
    };
    // The normal screenshot uses the test-only hold policy: it freezes the
    // splash at the final milestone and full opacity, so the screendump cannot
    // land part-way through the TSC-driven fade. The panic case needs the real
    // fade path and is verified by its red backdrop, not the golden image.
    set_cmdline(Some(if panic { "splash=on" } else { "splash=hold" }));
    let build = iso_test(features);
    set_cmdline(None);
    build?;

    let accel = QTEST_ACCEL
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .unwrap_or_else(default_accel);
    let cpu = QTEST_CPU.lock().ok().and_then(|guard| guard.clone());
    let cpu_label = cpu
        .clone()
        .unwrap_or_else(|| "qemu64 (QEMU default)".to_string());
    let smp = QTEST_SMP.load(Ordering::Relaxed);
    remember_context(accel.label(), &cpu_label, smp);
    step(&format!(
        "qtest case '{name}' (headless UEFI, {}, cpu {cpu_label})",
        accel.label()
    ));
    println!(
        "xtask: qtest '{name}' accelerator={} cpu={}",
        accel.label(),
        cpu_label
    );

    let config = RunConfig {
        bios: false,
        headless: true,
        gdb: false,
        memory_mb: 512,
        smp,
        accel,
        cpu: cpu.clone(),
    };
    let socket = root().join(format!("target/qtest-{name}.mon"));
    let _ = fs::remove_file(&socket);
    let monitor_arg = format!("unix:{},server,nowait", socket.display());
    let mut cmd = qemu_command(&config, Some(&monitor_arg))?;
    cmd.arg("-device")
        .arg("isa-debug-exit,iobase=0xf4,iosize=0x04");
    // Force the OVMF GOP to the resolution the golden scene was rendered at.
    cmd.arg("-vga")
        .arg("none")
        .arg("-device")
        .arg("VGA,edid=on,xres=1024,yres=768");
    record_qemu_command(name, &cmd);

    let log_dir = root().join("target");
    fs::create_dir_all(&log_dir).map_err(|e| format!("create target dir: {e}"))?;
    let log = log_dir.join(format!("qtest-{name}.log"));
    let log_file = fs::File::create(&log).map_err(|e| format!("create qtest log: {e}"))?;
    let mut child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn QEMU: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(150);
    // QEMU's HMP `screendump` takes one filename and splits on whitespace. The
    // workspace path contains a space, so pass a relative path; QEMU runs with
    // the repository root as its working directory.
    let before_relative = format!("target/qtest-{name}-before.ppm");
    let after_relative = format!("target/qtest-{name}-after.ppm");
    let before = log_dir.join(format!("qtest-{name}-before.ppm"));
    let after = log_dir.join(format!("qtest-{name}-after.ppm"));
    let _ = fs::remove_file(&before);
    let _ = fs::remove_file(&after);

    let result = (|| -> Result<(), String> {
        wait_for_marker(
            &log,
            if panic {
                "PANIC: qtest splash panic"
            } else {
                "QTEST: splash hold"
            },
            deadline,
            name,
        )?;
        let mut monitor = connect_monitor(&socket, deadline, name)?;
        drain_monitor(&mut monitor);
        monitor_command(&mut monitor, &format!("screendump {before_relative}"))?;
        let first = wait_for_screendump(&before, deadline, name)?;
        if panic {
            verify_panic_scene(&first)?;
        } else {
            verify_splash_scene(&first)?;
            wait_for_marker(&log, "QTEST: splash handoff", deadline, name)?;
            monitor_command(&mut monitor, &format!("screendump {after_relative}"))?;
            let second = wait_for_screendump(&after, deadline, name)?;
            verify_console_after_handoff(&second)?;
        }
        Ok(())
    })();

    let status = loop {
        match child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(&socket);
                    return Err(format!("qtest case '{name}' timed out after 150 s"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    let _ = fs::remove_file(&socket);
    result?;
    let expected = if panic { 35 } else { 73 };
    if status.code() != Some(expected) {
        return Err(format!(
            "qtest case '{name}': expected QEMU exit code {expected}, got {status}"
        ));
    }
    println!(
        "qtest case '{name}' passed: accelerator={} cpu={} screenshots verified, QEMU exited with code {expected}",
        accel.label(),
        cpu_label,
    );
    Ok(())
}

fn splash_case() -> Result<(), String> {
    splash_screenshot_case(false)
}

fn splash_panic_case() -> Result<(), String> {
    splash_screenshot_case(true)
}

/// Parse `--case <name>` from the qtest argument list.
fn parse_case(args: &[String]) -> Result<String, String> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--case" {
            return args.get(index + 1).cloned().ok_or_else(|| {
                "--case requires normal, panic, double-fault, ro-page, stack-overflow, lockdep, input, virtio-blk, nvme, shutdown, or all"
                    .to_string()
            });
        }
        index += 1;
    }
    Ok("all".to_string())
}

/// Turn a feature list into an `iso` argument vector.
fn feature_args(features: &[&str]) -> Vec<String> {
    if features.is_empty() {
        Vec::new()
    } else {
        vec!["--features".to_string(), features.join(",")]
    }
}

/// Build the legacy test image (self-tests + checkpoints) for a qtest case.
fn iso_test(features: &[&str]) -> Result<(), String> {
    let mut args = vec!["--test".to_string()];
    args.extend(feature_args(features));
    iso(&args)
}

/// Build the ISO for one feature set, boot it headless, and check the serial
/// markers and exit code.
fn run_qtest_case(
    name: &str,
    features: &[&str],
    markers: &[&str],
    expected_exit: i32,
) -> Result<(), String> {
    run_qtest_case_with_cpu(name, features, markers, expected_exit, None)
}

fn run_qtest_case_with_cpu(
    name: &str,
    features: &[&str],
    markers: &[&str],
    expected_exit: i32,
    cpu: Option<&str>,
) -> Result<(), String> {
    run_qtest_full(
        name,
        features,
        markers,
        expected_exit,
        cpu,
        &[],
        true,
        None,
        60,
    )
}

/// Set the Limine command line for the next ISO build.
fn set_cmdline(cmdline: Option<&str>) {
    if let Ok(mut guard) = QTEST_CMDLINE.lock() {
        *guard = cmdline.map(str::to_string);
    }
}

/// The common QEMU test driver.
///
/// `inject` is `Some((ready_marker, monitor_commands))` for cases that need a
/// QEMU monitor socket: the commands are written once the kernel prints the
/// ready marker.
#[allow(clippy::too_many_arguments)]
fn run_qtest_full(
    name: &str,
    features: &[&str],
    markers: &[&str],
    expected_exit: i32,
    cpu: Option<&str>,
    extra_args: &[String],
    debug_exit: bool,
    inject: Option<(&str, &[u8])>,
    timeout_secs: u64,
) -> Result<(), String> {
    let timeout_secs = capped_timeout(timeout_secs);
    let boot_existing = QTEST_ISO.lock().ok().and_then(|guard| guard.clone());
    if boot_existing.is_none() {
        iso_test(features)?;
    }

    let accel = QTEST_ACCEL
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .unwrap_or_else(default_accel);
    let global_cpu = QTEST_CPU.lock().ok().and_then(|guard| guard.clone());
    // Inside the matrix a case that explicitly needs a CPU model (SMEP/SMAP
    // negative tests need `max`) keeps it; otherwise the matrix combination
    // wins. On the command line an explicit `--cpu` always wins.
    let selected_cpu = if QTEST_MATRIX_ACTIVE.load(Ordering::Relaxed) {
        cpu.map(str::to_string).or(global_cpu)
    } else {
        global_cpu.or_else(|| cpu.map(str::to_string))
    };
    let cpu_label = selected_cpu
        .clone()
        .unwrap_or_else(|| "qemu64 (QEMU default)".to_string());
    let smp = QTEST_SMP.load(Ordering::Relaxed);
    remember_context(accel.label(), &cpu_label, smp);
    step(&format!(
        "qtest case '{name}' (headless UEFI, {}, cpu {cpu_label})",
        accel.label()
    ));
    println!(
        "xtask: qtest '{name}' accelerator={} cpu={}",
        accel.label(),
        cpu_label
    );

    let config = RunConfig {
        bios: false,
        headless: true,
        gdb: false,
        memory_mb: 512,
        smp,
        accel,
        cpu: selected_cpu,
    };
    let monitor_socket = inject.map(|_| root().join(format!("target/qtest-{name}.mon")));
    if let Some(socket) = &monitor_socket {
        let _ = fs::remove_file(socket);
    }
    let monitor_arg = monitor_socket
        .as_ref()
        .map(|path| format!("unix:{},server,nowait", path.display()));
    let mut cmd = qemu_command(&config, monitor_arg.as_deref())?;
    if debug_exit {
        cmd.arg("-device")
            .arg("isa-debug-exit,iobase=0xf4,iosize=0x04");
    }
    for argument in extra_args {
        cmd.arg(argument);
    }
    record_qemu_command(name, &cmd);

    // Keep logs under `target/`: `iso()` rebuilds and removes `iso_root/`, so
    // storing them there would delete the previous case's evidence.
    let log_dir = root().join("target");
    fs::create_dir_all(&log_dir).map_err(|e| format!("create target dir: {e}"))?;
    let log = log_dir.join(format!("qtest-{name}.log"));
    let log_file = fs::File::create(&log).map_err(|e| format!("create qtest log: {e}"))?;

    let mut child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn QEMU: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    if let (Some((ready_marker, commands)), Some(socket)) = (inject, &monitor_socket) {
        wait_for_marker(&log, ready_marker, deadline, name)?;
        let mut monitor = connect_monitor(socket, deadline, name)?;
        monitor
            .write_all(commands)
            .map_err(|e| format!("write monitor commands: {e}"))?;
        monitor
            .flush()
            .map_err(|e| format!("flush monitor commands: {e}"))?;
        // Surface HMP errors (for example an unknown key name) instead of
        // silently waiting for events that will never arrive.
        monitor
            .set_read_timeout(Some(Duration::from_millis(300)))
            .map_err(|e| format!("monitor timeout: {e}"))?;
        let mut response = [0u8; 1024];
        if let Ok(count) = monitor.read(&mut response) {
            eprintln!("monitor: {}", String::from_utf8_lossy(&response[..count]));
        }
    }

    let status = loop {
        match child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "qtest case '{name}' timed out after {timeout_secs} s"
                    ));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    if let Some(socket) = &monitor_socket {
        let _ = fs::remove_file(socket);
    }

    // Fuzzed debug output may contain non-UTF-8 bytes (a random syscall can
    // legitimately print a buffer); markers are ASCII, so a lossy decode is
    // the right comparison here.
    let output =
        String::from_utf8_lossy(&fs::read(&log).map_err(|e| format!("read qtest log: {e}"))?)
            .into_owned();
    for marker in markers {
        if !output.contains(*marker) {
            return Err(format!(
                "qtest case '{name}': marker '{marker}' not found in serial output:\n{output}"
            ));
        }
    }
    if status.code() != Some(expected_exit) {
        return Err(format!(
            "qtest case '{name}': expected QEMU exit code {expected_exit}, got {status}\n{output}"
        ));
    }
    println!(
        "qtest case '{name}' passed: accelerator={} cpu={} markers seen, QEMU exited with code {expected_exit}",
        accel.label(),
        cpu_label,
    );
    Ok(())
}

/// Poll a log file until it contains `marker`.
fn wait_for_marker(log: &Path, marker: &str, deadline: Instant, name: &str) -> Result<(), String> {
    loop {
        if let Ok(output) = fs::read_to_string(log) {
            if output.contains(marker) {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("qtest case '{name}': '{marker}' never appeared"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Connect to the QEMU monitor socket, retrying until the server listens.
fn connect_monitor(socket: &Path, deadline: Instant, name: &str) -> Result<UnixStream, String> {
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "qtest case '{name}': cannot connect to the monitor: {error}"
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// `crash-loop [--iterations N]` — boot fsstress, SIGKILL QEMU, repair, verify.
///
/// The image is reused across iterations. After each kill cfsck rebuilds the
/// free map from the retained roots, then a second cfsck run must be clean.
fn crash_loop(args: &[String]) -> Result<(), String> {
    let mut iterations = 100usize;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--iterations" => {
                index += 1;
                iterations = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| "--iterations requires a number".to_string())?;
            }
            other => return Err(format!("unknown `crash-loop` flag: {other}")),
        }
        index += 1;
    }
    step("build userland (release)");
    userland_package_in(None, "centaur-init", "build", &["--release"], &["selftest"])?;
    userland_package_in(
        None,
        "centaur-utils",
        "build",
        &["--release"],
        &["selftest"],
    )?;
    cargo(&["build", "-p", "centaur-tools", "--release"])?;
    let cfsck = root().join("target/release/cfsck");
    if !cfsck.exists() {
        return Err(format!("cfsck binary missing at {}", cfsck.display()));
    }
    let disk = root().join("target/crash-loop.img");
    let _ = fs::remove_file(&disk);
    mkdisk(&[
        "--path".to_string(),
        disk.display().to_string(),
        "--size-mb".to_string(),
        "64".to_string(),
        "--full".to_string(),
        "--fsstress-seconds".to_string(),
        "300".to_string(),
    ])?;
    step("build crash-loop ISO");
    iso_test(&[])?;

    let accel = default_accel();
    let mut passed = 0usize;
    for iteration in 1..=iterations {
        let log = root().join(format!("target/crash-loop-{iteration}.log"));
        let log_file = fs::File::create(&log).map_err(|e| format!("create log: {e}"))?;
        let config = RunConfig {
            bios: false,
            headless: true,
            gdb: false,
            memory_mb: 512,
            smp: 4,
            accel,
            cpu: None,
        };
        let mut cmd = qemu_command(&config, None)?;
        cmd.arg("-device")
            .arg("isa-debug-exit,iobase=0xf4,iosize=0x04")
            .arg("-drive")
            .arg(format!(
                "if=none,id=crash0,format=raw,file={}",
                disk.display()
            ))
            .arg("-device")
            .arg("virtio-blk-pci,drive=crash0")
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::inherit())
            .stdin(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("spawn QEMU: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut started = false;
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(&log) {
                if text.contains("QTEST: fsstress start") {
                    started = true;
                    break;
                }
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if !started {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "iteration {iteration}: fsstress did not start; log {}",
                log.display()
            ));
        }
        let jitter = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as u64 % 1_400 + 100)
            .unwrap_or(500);
        thread::sleep(Duration::from_millis(jitter));
        let _ = child.kill();
        let _ = child.wait();

        let repair = Command::new(&cfsck)
            .arg("--repair")
            .arg(&disk)
            .output()
            .map_err(|e| format!("run cfsck --repair: {e}"))?;
        if !repair.status.success() {
            return Err(format!(
                "iteration {iteration}: repair failed: {}",
                String::from_utf8_lossy(&repair.stderr)
            ));
        }
        let clean = Command::new(&cfsck)
            .arg(&disk)
            .output()
            .map_err(|e| format!("run cfsck: {e}"))?;
        if !clean.status.success() {
            return Err(format!(
                "iteration {iteration}: cfsck not clean: {}",
                String::from_utf8_lossy(&clean.stderr)
            ));
        }
        passed += 1;
        if iteration % 10 == 0 || iteration == iterations {
            println!(
                "crash-loop: {iteration}/{iterations} passed (accelerator={}, smp=4)",
                accel.label()
            );
        }
    }
    println!("crash-loop: {passed}/{iterations} iterations clean");
    Ok(())
}

/// `disk [--path PATH] [--size-mb N]` — create a raw disk image for qtest.
fn disk(args: &[String]) -> Result<(), String> {
    let mut path = root().join("target/qtest-disk.img");
    let mut megabytes = 8u64;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--path" => {
                index += 1;
                path = PathBuf::from(
                    args.get(index)
                        .ok_or_else(|| "--path requires a path".to_string())?,
                );
            }
            "--size-mb" => {
                index += 1;
                megabytes = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| "--size-mb requires a number".to_string())?;
            }
            other => return Err(format!("unknown `disk` flag: {other}")),
        }
        index += 1;
    }
    create_disk(&path, megabytes)?;
    println!("disk image {} ({} MiB)", path.display(), megabytes);
    Ok(())
}

/// Create or replace a file in a CentaurFS image.
fn put_image_file(
    filesystem: &mut centaur_fs::FileSystem<centaur_fs::mem::MemDevice>,
    directory: u64,
    name: &str,
    data: &[u8],
) -> Result<u64, String> {
    let inode = match filesystem.create(directory, name, centaur_fs::FileType::File) {
        Ok(inode) => inode,
        Err(centaur_fs::FsError::Exists) => {
            filesystem
                .unlink(directory, name)
                .map_err(|e| format!("replace {name}: {e}"))?;
            filesystem
                .create(directory, name, centaur_fs::FileType::File)
                .map_err(|e| format!("recreate {name}: {e}"))?
        }
        Err(error) => return Err(format!("create {name}: {error}")),
    };
    filesystem
        .write(inode, 0, data)
        .map_err(|e| format!("write {name}: {e}"))?;
    Ok(inode)
}

/// `mkdisk [--path PATH] [--size-mb N]` — build a populated CentaurFS image.
fn mkdisk(args: &[String]) -> Result<(), String> {
    let mut path = root().join("target/centaur-root.img");
    let mut megabytes = 16u64;
    let mut full = false;
    let mut product = false;
    let mut interactive = false;
    let mut nettest = false;
    let mut fsstress_seconds = 20u64;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--full" => full = true,
            "--product" => product = true,
            "--interactive" => interactive = true,
            "--net" => nettest = true,
            "--fsstress-seconds" => {
                index += 1;
                fsstress_seconds = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| "--fsstress-seconds requires a number".to_string())?;
            }
            "--path" => {
                index += 1;
                path = PathBuf::from(
                    args.get(index)
                        .ok_or_else(|| "--path requires a path".to_string())?,
                );
            }
            "--size-mb" => {
                index += 1;
                megabytes = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| "--size-mb requires a number".to_string())?;
            }
            other => return Err(format!("unknown `mkdisk` flag: {other}")),
        }
        index += 1;
    }
    if product {
        if full || interactive || nettest {
            return Err(
                "--product cannot be combined with --full, --interactive, or --net".to_string(),
            );
        }
        return mkdisk_product(&path, megabytes);
    }

    step("build userland (release)");
    userland_package_in(None, "centaur-init", "build", &["--release"], &["selftest"])?;
    userland_package_in(
        None,
        "centaur-utils",
        "build",
        &["--release"],
        &["selftest"],
    )?;
    let init_elf = root()
        .join("target/x86_64-centaur-user/release")
        .join(INIT_BIN);
    let init_bytes = fs::read(&init_elf).map_err(|e| format!("read init: {e}"))?;
    let crashlog_elf = root()
        .join("target/x86_64-centaur-user/release")
        .join("crashlog");
    let crashlog_bytes = fs::read(&crashlog_elf).map_err(|e| format!("read crashlog: {e}"))?;
    let bench_elf = root()
        .join("target/x86_64-centaur-user/release")
        .join("bench");
    let bench_bytes = fs::read(&bench_elf).map_err(|e| format!("read bench: {e}"))?;

    step("mkfs-centaurfs");
    // Reserve a tail outside the filesystem for the crash record. The kernel
    // only persists a panic when it can prove this gap exists.
    let total_bytes = megabytes as usize * 1024 * 1024;
    let reserved = 64 * 1024;
    let usable_bytes = total_bytes.saturating_sub(reserved);
    let device = centaur_fs::mem::MemDevice::from_bytes(vec![0u8; usable_bytes], 512);
    let mut filesystem =
        centaur_fs::FileSystem::format(device.clone()).map_err(|e| format!("format: {e}"))?;
    let bin = filesystem
        .create(centaur_fs::ROOT_INO, "bin", centaur_fs::FileType::Directory)
        .map_err(|e| format!("mkdir bin: {e}"))?;
    let init = filesystem
        .create(bin, "init", centaur_fs::FileType::File)
        .map_err(|e| format!("create init: {e}"))?;
    filesystem
        .write(init, 0, &init_bytes)
        .map_err(|e| format!("write init: {e}"))?;
    let etc = filesystem
        .create(centaur_fs::ROOT_INO, "etc", centaur_fs::FileType::Directory)
        .map_err(|e| format!("mkdir etc: {e}"))?;
    let hello = filesystem
        .create(etc, "hello.txt", centaur_fs::FileType::File)
        .map_err(|e| format!("create hello: {e}"))?;
    filesystem
        .write(hello, 0, b"hello from disk\n")
        .map_err(|e| format!("write hello: {e}"))?;
    let persist = filesystem
        .create(etc, "persist.txt", centaur_fs::FileType::File)
        .map_err(|e| format!("create persist: {e}"))?;
    filesystem
        .write(persist, 0, b"original\n")
        .map_err(|e| format!("write persist: {e}"))?;
    let crashlog = filesystem
        .create(bin, "crashlog", centaur_fs::FileType::File)
        .map_err(|e| format!("create crashlog: {e}"))?;
    filesystem
        .write(crashlog, 0, &crashlog_bytes)
        .map_err(|e| format!("write crashlog: {e}"))?;
    let crash_marker = filesystem
        .create(etc, "crashlog", centaur_fs::FileType::File)
        .map_err(|e| format!("create crash marker: {e}"))?;
    filesystem
        .write(crash_marker, 0, b"1\n")
        .map_err(|e| format!("write crash marker: {e}"))?;
    let bench = filesystem
        .create(bin, "bench", centaur_fs::FileType::File)
        .map_err(|e| format!("create bench: {e}"))?;
    filesystem
        .write(bench, 0, &bench_bytes)
        .map_err(|e| format!("write bench: {e}"))?;
    let bench_marker = filesystem
        .create(etc, "bench", centaur_fs::FileType::File)
        .map_err(|e| format!("create bench marker: {e}"))?;
    filesystem
        .write(bench_marker, 0, b"1\n")
        .map_err(|e| format!("write bench marker: {e}"))?;
    if full {
        // Populate the same userland tree the initramfs ISO carries, so the
        // CFS-root shell/utility/async/fsstress tests exercise the disk path.
        let release = root().join("target/x86_64-centaur-user/release");
        for binary in USER_BINS {
            let bytes =
                fs::read(release.join(binary)).map_err(|e| format!("read {binary}: {e}"))?;
            put_image_file(&mut filesystem, bin, binary, &bytes)?;
        }
        let manifests = filesystem
            .create(etc, "manifests", centaur_fs::FileType::Directory)
            .map_err(|e| format!("mkdir manifests: {e}"))?;
        let services = b"# CentaurOS services\n\
crasher /bin/crasher\n\
shell /bin/shell\n";
        let policy = b"default_read = []\n\
default_write = []\n\
default_net = false\n\
default_spawn = false\n\
default_trace = false\n\
\n\
[role.user]\n\
read = [\"/etc\", \"/bin\"]\n\
write = []\n\
net = false\n\
spawn = false\n\
trace = false\n";
        let script = b"uname\n\
expect CentaurOS\n\
echo hello\n\
expect hello\n\
/bin/ls / | where size > 1kb\n\
expect big.log\n\
expect wide.dat\n\
stat etc/hello.txt\n\
expect size\n\
cat etc/hello.txt\n\
expect hello from userland\n\
ps\n\
expect init\n\
free\n\
expect total\n";
        let extra: [(&str, &[u8]); 5] = [
            ("services", services),
            ("policy.toml", policy),
            ("utiltest.script", script),
            ("hello.txt", b"hello from userland\n"),
            ("cfsfull", b"1\n"),
        ];
        for (name, data) in extra {
            put_image_file(&mut filesystem, etc, name, data)?;
        }
        let stress_seconds = format!("{fsstress_seconds}\n");
        put_image_file(&mut filesystem, etc, "fsstress", stress_seconds.as_bytes())?;
        if interactive {
            put_image_file(&mut filesystem, etc, "interactive", b"1\n")?;
        }
        if nettest {
            put_image_file(&mut filesystem, etc, "nettest", nettest_target().as_bytes())?;
        }
        for (name, data) in [
            ("big.log", vec![b'X'; 2048]),
            ("wide.dat", vec![b'W'; 4096]),
            ("small.txt", b"small file\n\n".to_vec()),
        ] {
            put_image_file(&mut filesystem, centaur_fs::ROOT_INO, name, &data)?;
        }
        let manifest = b"name = \"hello\"\n\
version = \"1.0.0\"\n\
role = \"user\"\n\
optional = false\n\
fs_read = [\"/etc\"]\n\
fs_write = []\n\
net = false\n\
spawn = false\n\
trace = false\n";
        put_image_file(&mut filesystem, manifests, "hello.toml", manifest)?;
    }
    filesystem.fsync().map_err(|e| format!("fsync: {e}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create disk dir: {e}"))?;
    }
    fs::write(&path, device.image()).map_err(|e| format!("write {}: {e}", path.display()))?;
    // Pad to the full image size so the reserved crash tail exists on the
    // block device even though CentaurFS does not own it.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    file.set_len(total_bytes as u64)
        .map_err(|e| format!("size {}: {e}", path.display()))?;
    println!(
        "centaurfs image {} ({} MiB, init {} bytes, crash tail {} KiB)",
        path.display(),
        megabytes,
        init_bytes.len(),
        reserved / 1024
    );
    Ok(())
}

/// Build a product CentaurFS image: product PID 1, product utilities, and
/// `/etc/boot.toml`, with no test-only programs or markers.
fn mkdisk_product(path: &Path, megabytes: u64) -> Result<(), String> {
    step("build product userland (release)");
    userland_package_in(None, "centaur-init", "build", &["--release"], &[])?;
    userland_package_in(None, "centaur-utils", "build", &["--release"], &[])?;
    let release = root().join("target/x86_64-centaur-user/release");
    let init_bytes =
        fs::read(release.join(INIT_BIN)).map_err(|e| format!("read product init: {e}"))?;
    let boot_config =
        fs::read(root().join("boot/boot.toml")).map_err(|e| format!("read boot.toml: {e}"))?;

    step("mkfs-centaurfs (product)");
    let total_bytes = megabytes as usize * 1024 * 1024;
    let reserved = 64 * 1024;
    let usable_bytes = total_bytes.saturating_sub(reserved);
    let device = centaur_fs::mem::MemDevice::from_bytes(vec![0u8; usable_bytes], 512);
    let mut filesystem =
        centaur_fs::FileSystem::format(device.clone()).map_err(|e| format!("format: {e}"))?;
    let bin = filesystem
        .create(centaur_fs::ROOT_INO, "bin", centaur_fs::FileType::Directory)
        .map_err(|e| format!("mkdir bin: {e}"))?;
    let init = filesystem
        .create(bin, "init", centaur_fs::FileType::File)
        .map_err(|e| format!("create init: {e}"))?;
    filesystem
        .write(init, 0, &init_bytes)
        .map_err(|e| format!("write init: {e}"))?;
    for binary in PRODUCT_BINS {
        let bytes =
            fs::read(release.join(binary)).map_err(|e| format!("read product {binary}: {e}"))?;
        put_image_file(&mut filesystem, bin, binary, &bytes)?;
    }
    let etc = filesystem
        .create(centaur_fs::ROOT_INO, "etc", centaur_fs::FileType::Directory)
        .map_err(|e| format!("mkdir etc: {e}"))?;
    put_image_file(&mut filesystem, etc, "boot.toml", &boot_config)?;
    put_image_file(&mut filesystem, etc, "hello.txt", b"hello from disk\n")?;
    filesystem.fsync().map_err(|e| format!("fsync: {e}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create disk dir: {e}"))?;
    }
    fs::write(path, device.image()).map_err(|e| format!("write {}: {e}", path.display()))?;
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    file.set_len(total_bytes as u64)
        .map_err(|e| format!("size {}: {e}", path.display()))?;
    println!(
        "product centaurfs image {} ({} MiB, init {} bytes, {} utilities)",
        path.display(),
        megabytes,
        init_bytes.len(),
        PRODUCT_BINS.len(),
    );
    Ok(())
}

/// Create a sparse raw image if it does not already have the requested size.
fn create_disk(path: &Path, megabytes: u64) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create disk dir: {e}"))?;
    }
    let length = megabytes.saturating_mul(1024 * 1024);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("create disk image {}: {e}", path.display()))?;
    let current = file
        .metadata()
        .map_err(|e| format!("stat disk image: {e}"))?
        .len();
    if current != length {
        file.set_len(length)
            .map_err(|e| format!("size disk image: {e}"))?;
    }
    Ok(())
}

/// `bench [--runs N] [--update-docs] [--accel kvm|tcg] [--cpu MODEL]` — boot
/// benchmarks, aggregate, and emit JSON plus markdown.
fn bench(args: &[String]) -> Result<(), String> {
    let mut runs = 3usize;
    let mut update_docs = false;
    let mut requested_accel: Option<Accel> = None;
    let mut cpu: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--runs" => {
                index += 1;
                runs = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .filter(|value| *value > 0)
                    .ok_or("--runs requires a positive number")?;
            }
            "--update-docs" => update_docs = true,
            "--accel" => {
                index += 1;
                let value = args.get(index).ok_or("--accel requires kvm or tcg")?;
                requested_accel = Some(
                    Accel::parse(value)
                        .ok_or_else(|| format!("unknown --accel value `{value}`"))?,
                );
            }
            "--cpu" => {
                index += 1;
                cpu = Some(
                    args.get(index)
                        .ok_or("--cpu requires a model name")?
                        .clone(),
                );
            }
            other => return Err(format!("unknown `bench` flag: {other}")),
        }
        index += 1;
    }

    let accel = match requested_accel {
        Some(Accel::Kvm) if !kvm_usable() => {
            return Err(
                "bench: KVM was requested but /dev/kvm is not usable; refusing to fall back to TCG"
                    .to_string(),
            );
        }
        Some(accel) => accel,
        None => default_accel(),
    };
    if accel == Accel::Kvm && !kvm_usable() {
        return Err(
            "bench: KVM was selected but /dev/kvm is not usable; refusing to fall back to TCG"
                .to_string(),
        );
    }
    let kvm = accel == Accel::Kvm;
    let cpu_label = cpu
        .clone()
        .unwrap_or_else(|| if kvm { "host" } else { "qemu64" }.to_string());
    // Pin KVM benchmarks to the host CPU unless the caller chose a model.
    let effective_cpu = if kvm {
        Some(cpu.clone().unwrap_or_else(|| "host".to_string()))
    } else {
        cpu.clone()
    };

    let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut host_boot_ms: Vec<f64> = Vec::new();
    if kvm {
        step("bench kvm probe");
        let (_, output) = run_bench_vm(
            "kvm-probe",
            &["qtest-bench"],
            &[],
            true,
            true,
            effective_cpu.as_deref(),
        )?;
        if !output.contains("BENCH: done") {
            return Err(
                "bench: KVM was requested but the probe did not reach `BENCH: done`; refusing to fall back to TCG"
                    .to_string(),
            );
        }
    }

    println!("xtask: bench accelerator={} cpu={cpu_label}", accel.label());

    // Privileged measurements: demand-zero faults and the exact trace branch.
    for run in 0..runs {
        step(&format!("bench kernel run {}/{}", run + 1, runs));
        let (_, output) = run_bench_vm(
            &format!("kernel-{run}"),
            &["qtest-bench"],
            &[],
            true,
            kvm,
            effective_cpu.as_deref(),
        )?;
        collect_bench(&output, &mut samples);
    }

    // In-kernel TCP loopback (10 MiB, checksummed, no NIC).
    for run in 0..runs {
        step(&format!("bench tcp run {}/{}", run + 1, runs));
        let (_, output) = run_bench_vm(
            &format!("tcp-{run}"),
            &["qtest-net-tcp"],
            &[],
            true,
            kvm,
            effective_cpu.as_deref(),
        )?;
        collect_bench(&output, &mut samples);
    }

    // CFS sequential/random I/O on both block drivers.
    for device in ["virtio", "nvme"] {
        let disk = root().join(format!("target/bench-{device}.img"));
        let _ = fs::remove_file(&disk);
        mkdisk(&[
            "--path".to_string(),
            disk.display().to_string(),
            "--size-mb".to_string(),
            "16".to_string(),
        ])?;
        let (extra, _) = match device {
            "nvme" => (
                vec![
                    "-drive".to_string(),
                    format!("if=none,id=bench0,format=raw,file={}", disk.display()),
                    "-device".to_string(),
                    "nvme,drive=bench0,serial=centaurbench".to_string(),
                ],
                (),
            ),
            _ => (
                vec![
                    "-drive".to_string(),
                    format!("if=none,id=bench0,format=raw,file={}", disk.display()),
                    "-device".to_string(),
                    "virtio-blk-pci,drive=bench0".to_string(),
                ],
                (),
            ),
        };
        BENCH_ISO.store(true, Ordering::Relaxed);
        for run in 0..runs {
            step(&format!("bench cfs-{device} run {}/{}", run + 1, runs));
            let (elapsed, output) = run_bench_vm(
                &format!("cfs-{device}-{run}"),
                &[],
                &extra,
                true,
                kvm,
                effective_cpu.as_deref(),
            )?;
            collect_bench_device(&output, device, &mut samples);
            host_boot_ms.push(elapsed.as_secs_f64() * 1_000.0);
        }
        BENCH_ISO.store(false, Ordering::Relaxed);
    }

    let qemu = command_version("qemu-system-x86_64", &["--version"]);
    let cpu_model = host_cpu_model();
    let json = render_bench_json(&samples, &host_boot_ms, runs, kvm, &cpu_model, &qemu);
    let markdown = render_bench_markdown(&samples, &host_boot_ms, runs, kvm, &cpu_model, &qemu);
    let json_path = root().join("target/bench.json");
    let md_path = root().join("docs/benchmarks.md");
    fs::write(&json_path, &json).map_err(|e| format!("write bench JSON: {e}"))?;
    if update_docs {
        fs::write(&md_path, &markdown).map_err(|e| format!("write docs/benchmarks.md: {e}"))?;
        let book = root().join("docs/src/benchmarks.md");
        fs::write(&book, &markdown).map_err(|e| format!("write docs/src/benchmarks.md: {e}"))?;
    }
    fs::write(root().join("target/bench.md"), &markdown)
        .map_err(|e| format!("write bench markdown: {e}"))?;
    print!("{markdown}");
    println!("bench JSON: {}", json_path.display());
    Ok(())
}

/// Run one benchmark QEMU boot, returning elapsed host time and serial output.
fn run_bench_vm(
    name: &str,
    features: &[&str],
    extra_args: &[String],
    debug_exit: bool,
    kvm: bool,
    cpu: Option<&str>,
) -> Result<(Duration, String), String> {
    iso_test(features)?;
    let config = RunConfig {
        bios: false,
        headless: true,
        gdb: false,
        memory_mb: 512,
        smp: 1,
        accel: if kvm { Accel::Kvm } else { Accel::Tcg },
        cpu: cpu.map(str::to_string),
    };
    let mut cmd = qemu_command(&config, None)?;
    if debug_exit {
        cmd.arg("-device")
            .arg("isa-debug-exit,iobase=0xf4,iosize=0x04");
    }
    for argument in extra_args {
        cmd.arg(argument);
    }
    let log_dir = root().join("target");
    fs::create_dir_all(&log_dir).map_err(|e| format!("create target dir: {e}"))?;
    let log = log_dir.join(format!("bench-{name}.log"));
    let log_file = fs::File::create(&log).map_err(|e| format!("create bench log: {e}"))?;
    let start = Instant::now();
    let mut child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn QEMU: {e}"))?;
    let deadline = start + Duration::from_secs(300);
    loop {
        match child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            Some(_) => break,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("bench '{name}' timed out"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let elapsed = start.elapsed();
    let output = fs::read_to_string(&log).map_err(|e| format!("read bench log: {e}"))?;
    Ok((elapsed, output))
}

/// Collect every `BENCH: key=value` line from `output`.
fn collect_bench(output: &str, samples: &mut BTreeMap<String, Vec<f64>>) {
    for line in output.lines() {
        let Some(rest) = line.find("BENCH: ").map(|index| &line[index + 7..]) else {
            continue;
        };
        let rest = rest.trim();
        let Some((key, value)) = rest.split_once('=') else {
            continue;
        };
        let value = value.split_whitespace().next().unwrap_or("");
        if let Ok(value) = value.parse::<f64>() {
            samples
                .entry(key.trim().to_string())
                .or_default()
                .push(value);
        }
    }
}

/// Collect `BENCH:` lines from a CFS run, prefixing file metrics with the
/// driver so virtio-blk and NVMe results do not merge.
fn collect_bench_device(output: &str, device: &str, samples: &mut BTreeMap<String, Vec<f64>>) {
    let mut local = BTreeMap::new();
    collect_bench(output, &mut local);
    for (key, values) in local {
        let key = match key.strip_prefix("cfs_") {
            Some(rest) => format!("cfs_{device}_{rest}"),
            None => key,
        };
        samples.entry(key).or_default().extend(values);
    }
}

/// Median of a sample set.
fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return 0.0;
    }
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    }
}

/// Nearest-rank 99th percentile.
fn p99(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((sorted.len() as f64) * 0.99).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// Unit inferred from a metric name.
fn bench_unit(key: &str) -> &'static str {
    if key.ends_with("_ns") {
        "ns"
    } else if key.ends_with("_ms") {
        "ms"
    } else if key.ends_with("_mbps") {
        "MiB/s"
    } else if key.ends_with("_iops") {
        "ops/s"
    } else if key.ends_with("_hz") {
        "Hz"
    } else if key.contains("cycles") {
        "cycles"
    } else {
        "value"
    }
}

/// Build the machine-readable result document.
fn render_bench_json(
    samples: &BTreeMap<String, Vec<f64>>,
    host_boot_ms: &[f64],
    runs: usize,
    kvm: bool,
    cpu_model: &str,
    qemu: &str,
) -> String {
    let mut text = String::from("{\n  \"methodology\": {");
    text.push_str(&format!(
        "\"runs\": {}, \"kvm\": {}, \"cpu_model\": \"{}\", \"qemu\": \"{}\"",
        runs,
        kvm,
        escape_json(cpu_model),
        escape_json(qemu)
    ));
    text.push_str("},\n  \"results\": {\n");
    let mut first = true;
    if !host_boot_ms.is_empty() {
        text.push_str(&format!(
            "    \"host_boot_ms\": {{\"median\": {:.3}, \"p99\": {:.3}, \"unit\": \"ms\"}}",
            median(host_boot_ms),
            p99(host_boot_ms)
        ));
        first = false;
    }
    for (key, values) in samples {
        if !first {
            text.push_str(",\n");
        }
        first = false;
        text.push_str(&format!(
            "    \"{}\": {{\"median\": {:.3}, \"p99\": {:.3}, \"unit\": \"{}\", \"samples\": [{}]}}",
            escape_json(key),
            median(values),
            p99(values),
            bench_unit(key),
            values
                .iter()
                .map(|value| format!("{value:.3}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    text.push_str("\n  }\n}\n");
    text
}

/// Build the human-readable report.
fn render_bench_markdown(
    samples: &BTreeMap<String, Vec<f64>>,
    host_boot_ms: &[f64],
    runs: usize,
    kvm: bool,
    cpu_model: &str,
    qemu: &str,
) -> String {
    let date = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    render_bench_markdown_at(samples, host_boot_ms, runs, kvm, cpu_model, qemu, date)
}

/// Build the human-readable report with a fixed timestamp (for fixtures).
fn render_bench_markdown_at(
    samples: &BTreeMap<String, Vec<f64>>,
    host_boot_ms: &[f64],
    runs: usize,
    kvm: bool,
    cpu_model: &str,
    qemu: &str,
    date: u64,
) -> String {
    let mut text = String::from("# CentaurOS benchmarks\n\n");
    text.push_str("Generated by `cargo xtask bench --update-docs`. Do not edit by hand.\n\n");
    text.push_str("## Methodology\n\n");
    text.push_str(&format!(
        "- Host CPU: {cpu_model}\n- QEMU: {qemu}\n- KVM: {}\n- Runs: {runs}\n- Statistic: median and nearest-rank p99 across runs\n- Boot: headless UEFI, one vCPU, `-M q35`, 512 MiB, `isa-debug-exit`\n- Wall time (Unix seconds): {date}\n\n",
        if kvm { "on" } else { "off (TCG)" }
    ));
    text.push_str(
        "The TSC is the in-guest clock; host boot time is measured from QEMU spawn to\n\
         the benchmark process exiting. A TCG run is deliberately included when KVM is\n\
         unavailable: compare trends only between runs with the same accelerator.\n\n",
    );
    text.push_str("## Results\n\n| Metric | Median | p99 | Unit |\n|---|---:|---:|---|\n");
    if !host_boot_ms.is_empty() {
        text.push_str(&format!(
            "| host_boot_ms | {:.3} | {:.3} | ms |\n",
            median(host_boot_ms),
            p99(host_boot_ms)
        ));
    }
    for (key, values) in samples {
        text.push_str(&format!(
            "| {key} | {:.3} | {:.3} | {} |\n",
            median(values),
            p99(values),
            bench_unit(key)
        ));
    }
    text.push_str(
        "\n## Notes\n\n\
         - `page_fault_ns` is the demand-zero path in a throwaway user address space.\n\
         - `trace_disabled_cycles_per_call` is the macro's single load and branch;\n\
           `trace_enabled_cycles_per_call` includes `RDTSC`, the CPU index lookup, and\n\
           the ring append.\n\
         - `cfs_*` metrics are measured through the capability VFS on the mounted root;\n\
           the same tool runs on virtio-blk and NVMe images.\n\
         - `tcp_loopback_mbps` is the in-kernel 10 MiB loopback, not a NIC.\n\
         \n## Boot optimization log\n\n\
         - 2026-11-29: the exhaustive 10 000-iteration allocator stress moved from\n\
           ordinary boots to the `qtest-stress`/`qtest-soak` gates; ordinary boots run\n\
           1 000 iterations. Measured `boot_to_init_ns` fell from ~10.75 s to ~1.74 s on\n\
           the same TCG configuration.\n",
    );
    text
}

fn escape_json(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn command_version(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn host_cpu_model() -> String {
    fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("model name"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, value)| value.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// One variant of an ABI enum, parsed from `centaur-abi`.
struct EnumItem {
    name: String,
    value: i64,
    docs: String,
}

/// `gen-syscall-docs [--check]` — regenerate `docs/src/syscall-reference.md`
/// from `crates/centaur-abi/src/lib.rs`.
fn gen_syscall_docs(args: &[String]) -> Result<(), String> {
    let check = args.iter().any(|arg| arg == "--check");
    let source_path = root().join("crates/centaur-abi/src/lib.rs");
    let source = fs::read_to_string(&source_path)
        .map_err(|e| format!("read {}: {e}", source_path.display()))?;
    let rendered = render_syscall_reference(&source)?;
    let target = root().join("docs/src/syscall-reference.md");
    if check {
        let current = fs::read_to_string(&target).unwrap_or_default();
        if current != rendered {
            return Err(
                "docs/src/syscall-reference.md is stale; run `cargo xtask gen-syscall-docs`"
                    .to_string(),
            );
        }
        println!("syscall reference is up to date");
    } else {
        fs::write(&target, rendered).map_err(|e| format!("write {}: {e}", target.display()))?;
        println!("wrote {}", target.display());
    }
    Ok(())
}

/// `gen-utility-docs [--check]` — render the utilities reference from the
/// `Help` table in `userland/tools/src/help.rs`.
fn gen_utility_docs(args: &[String]) -> Result<(), String> {
    let check = args.iter().any(|arg| arg == "--check");
    let source_path = root().join("userland/tools/src/help.rs");
    let source = fs::read_to_string(&source_path)
        .map_err(|e| format!("read {}: {e}", source_path.display()))?;
    let rendered = render_utility_reference(&source)?;
    let target = root().join("docs/src/utilities.md");
    if check {
        let current = fs::read_to_string(&target).unwrap_or_default();
        if current != rendered {
            return Err(
                "docs/src/utilities.md is stale; run `cargo xtask gen-utility-docs`".to_string(),
            );
        }
        println!("utility reference is up to date");
    } else {
        fs::write(&target, rendered).map_err(|e| format!("write {}: {e}", target.display()))?;
        println!("wrote {}", target.display());
    }
    Ok(())
}

/// Render the utilities reference from the help table.
fn render_utility_reference(source: &str) -> Result<String, String> {
    use std::fmt::Write as _;
    let mut out = String::new();
    writeln!(out, "# Utilities reference\n").map_err(|e| e.to_string())?;
    writeln!(
        out,
        "Generated by `cargo xtask gen-utility-docs` from \
         `userland/tools/src/help.rs`. Do not edit by hand.\n"
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "Every tool reads stdin when it is given no file arguments (or when its \
         usage says so) and emits a typed table when its output is piped.\n"
    )
    .map_err(|e| e.to_string())?;
    let mut category = String::new();
    for block in source.split("    Help {").skip(1) {
        let body = block.split("},").next().unwrap_or(block);
        let name = quoted_field(body, "name")?;
        let tool_category = quoted_field(body, "category")?;
        let usage = quoted_field(body, "usage")?;
        let summary = quoted_field(body, "summary")?;
        let flags = quoted_field(body, "flags").unwrap_or_default();
        if tool_category != category {
            writeln!(out, "\n## {tool_category}\n").map_err(|e| e.to_string())?;
            writeln!(out, "| Command | Usage | Summary | Flags |").map_err(|e| e.to_string())?;
            writeln!(out, "|---|---|---|---|").map_err(|e| e.to_string())?;
            category = tool_category;
        }
        let escape = |text: &str| text.replace('|', "\\|");
        writeln!(
            out,
            "| `{}` | `{}` | {} | {} |",
            name,
            escape(&usage),
            escape(&summary),
            escape(&flags)
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Read a `field: "value"` string literal from a help record.
fn quoted_field(block: &str, field: &str) -> Result<String, String> {
    let marker = format!("{field}:");
    let start = block
        .find(&marker)
        .ok_or_else(|| format!("help record is missing `{field}`"))?;
    let rest = &block[start + marker.len()..];
    let open = rest
        .find('"')
        .ok_or_else(|| format!("help field `{field}` has no string"))?;
    let after = &rest[open + 1..];
    let close = after
        .find('"')
        .ok_or_else(|| format!("help field `{field}` has an unterminated string"))?;
    Ok(after[..close].to_string())
}

/// Render the syscall reference from ABI source text.
fn render_syscall_reference(source: &str) -> Result<String, String> {
    let syscalls = parse_docs_enum(source, "Syscall")?;
    let errors = parse_docs_enum(source, "Error")?;
    let abi_version = parse_const_text(source, "ABI_VERSION").unwrap_or_else(|| "?".to_string());
    let version_string =
        parse_string_const(source, "VERSION_STRING").unwrap_or_else(|| "?".to_string());

    let mut out = String::new();
    writeln!(out, "# Syscall reference\n").map_err(|e| e.to_string())?;
    writeln!(
        out,
        "Generated by `cargo xtask gen-syscall-docs` from \
         `crates/centaur-abi/src/lib.rs`. Do not edit by hand.\n"
    )
    .map_err(|e| e.to_string())?;
    writeln!(out, "- ABI version: **{abi_version}**").map_err(|e| e.to_string())?;
    writeln!(out, "- Version string: `{version_string}`\n").map_err(|e| e.to_string())?;

    writeln!(out, "## Calling convention\n").map_err(|e| e.to_string())?;
    writeln!(
        out,
        "The syscall number is passed in `RAX` and up to six arguments in \
         `RDI, RSI, RDX, R10, R8, R9`. The signed result is returned in `RAX`: \
         a non-negative value is a success payload, and a negative value is \
         `-errno`. `RCX` and `R11` are clobbered; every other register is \
         preserved.\n"
    )
    .map_err(|e| e.to_string())?;

    writeln!(out, "## Calls\n").map_err(|e| e.to_string())?;
    writeln!(out, "| # | Name | Rust variant | Summary |").map_err(|e| e.to_string())?;
    writeln!(out, "|---:|---|---|---|").map_err(|e| e.to_string())?;
    for item in &syscalls {
        let snake = snake_case(&item.name);
        writeln!(
            out,
            "| {} | `{}` | `Syscall::{}` | {} |",
            item.value,
            snake,
            item.name,
            markdown_cell(&item.docs)
        )
        .map_err(|e| e.to_string())?;
    }

    writeln!(out, "\n## Errors\n").map_err(|e| e.to_string())?;
    writeln!(out, "Errors are returned as `-errno`.\n").map_err(|e| e.to_string())?;
    writeln!(out, "| errno | Rust variant | Meaning |").map_err(|e| e.to_string())?;
    writeln!(out, "|---:|---|---|").map_err(|e| e.to_string())?;
    for item in &errors {
        writeln!(
            out,
            "| {} | `Error::{}` | {} |",
            item.value,
            item.name,
            markdown_cell(&item.docs)
        )
        .map_err(|e| e.to_string())?;
    }

    let groups = [
        ("Object kinds", "KIND_"),
        ("Capability rights", "RIGHT_"),
        ("Open flags", "OPEN_"),
        ("Trace operations", "TRACE_OP_"),
        ("Info kinds", "INFO_"),
        ("Ring operations", "RING_OP_"),
    ];
    for (title, prefix) in groups {
        let constants = parse_consts(source, prefix);
        if constants.is_empty() {
            continue;
        }
        writeln!(out, "\n## {title}\n").map_err(|e| e.to_string())?;
        writeln!(out, "| Constant | Value | Meaning |").map_err(|e| e.to_string())?;
        writeln!(out, "|---|---|---|").map_err(|e| e.to_string())?;
        for (name, value, docs) in constants {
            writeln!(out, "| `{name}` | `{value}` | {} |", markdown_cell(&docs))
                .map_err(|e| e.to_string())?;
        }
    }

    writeln!(
        out,
        "\n## See also\n\n- [System calls and ABI](./syscalls.md) for the \
         dispatch path and per-call rules.\n- [Capabilities](./capabilities.md) \
         for the rights model.\n- The `centaur-abi` crate is the source of \
         truth for every number above.\n"
    )
    .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Parse a documented `pub enum NAME { Variant = N, ... }` block.
fn parse_docs_enum(source: &str, name: &str) -> Result<Vec<EnumItem>, String> {
    let marker = format!("pub enum {name} {{");
    let start = source
        .find(&marker)
        .ok_or_else(|| format!("enum {name} not found in centaur-abi"))?;
    let body = &source[start + marker.len()..];
    let end = body
        .find("\n}")
        .ok_or_else(|| format!("unterminated enum {name}"))?;
    let mut docs: Vec<String> = Vec::new();
    let mut items = Vec::new();
    for raw in body[..end].lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("///") {
            docs.push(rest.trim().to_string());
            continue;
        }
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        let head = line.split(',').next().unwrap_or(line).trim();
        let Some((variant, value)) = head.split_once('=') else {
            continue;
        };
        let variant = variant.trim();
        let value = value
            .trim()
            .parse::<i64>()
            .map_err(|e| format!("bad value for {name}::{variant}: {e}"))?;
        items.push(EnumItem {
            name: variant.to_string(),
            value,
            docs: docs.join(" "),
        });
        docs.clear();
    }
    Ok(items)
}

/// Parse `pub const NAME: ... = VALUE;` and return the raw value expression.
fn parse_const_text(source: &str, name: &str) -> Option<String> {
    let needle = format!("pub const {name}:");
    for line in source.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(&needle) {
            if let Some((_, value)) = rest.split_once('=') {
                return Some(value.trim().trim_end_matches(';').trim().to_string());
            }
        }
    }
    None
}

/// Parse a string constant such as `pub const VERSION_STRING: &str = "..."`.
fn parse_string_const(source: &str, name: &str) -> Option<String> {
    let value = parse_const_text(source, name)?;
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .map(str::to_string)
}

/// Parse all documented constants with the given prefix.
fn parse_consts(source: &str, prefix: &str) -> Vec<(String, String, String)> {
    let mut docs: Vec<String> = Vec::new();
    let mut items = Vec::new();
    for raw in source.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("///") {
            docs.push(rest.trim().to_string());
            continue;
        }
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("pub const ") {
            if let Some((name, tail)) = rest.split_once(':') {
                if name.starts_with(prefix) {
                    if let Some((_, value)) = tail.split_once('=') {
                        items.push((
                            name.to_string(),
                            value.trim().trim_end_matches(';').trim().to_string(),
                            docs.join(" "),
                        ));
                        docs.clear();
                        continue;
                    }
                }
            }
        }
        docs.clear();
    }
    items
}

/// Convert a CamelCase variant name to the userland snake_case spelling.
fn snake_case(name: &str) -> String {
    let mut out = String::new();
    for (index, ch) in name.chars().enumerate() {
        if ch.is_uppercase() {
            if index != 0 {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Make a doc comment safe inside a Markdown table cell.
fn markdown_cell(text: &str) -> String {
    let cleaned = text
        .replace(['[', ']'], "")
        .replace('|', "\\|")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        "—".to_string()
    } else {
        cleaned
    }
}

/// `docs [--no-api]` — regenerate the reference, build the book, and publish
/// rustdoc under `docs/book/api`.
fn docs(args: &[String]) -> Result<(), String> {
    gen_syscall_docs(&[])?;
    step("mdbook");
    run("mdbook", &["build", "docs"])?;
    if !args.iter().any(|arg| arg == "--no-api") {
        build_api_docs()?;
    }
    Ok(())
}

/// Build rustdoc for host crates and the kernel and copy it into the book.
fn build_api_docs() -> Result<(), String> {
    step("rustdoc (host crates)");
    cargo(&["doc", "--no-deps"])?;
    step("rustdoc (kernel)");
    kernel("doc", &["--no-deps"], &[])?;

    let doc_root = root().join("target/doc");
    let kernel_doc = root().join("target/x86_64-centaur-kernel/doc/chiron");
    if kernel_doc.is_dir() {
        let destination = doc_root.join("chiron");
        if destination.exists() {
            fs::remove_dir_all(&destination).map_err(|e| format!("remove kernel docs: {e}"))?;
        }
        copy_dir(&kernel_doc, &destination)?;
    }
    write_api_index(&doc_root)?;

    let api = root().join("docs/book/api");
    if api.exists() {
        fs::remove_dir_all(&api).map_err(|e| format!("remove old api docs: {e}"))?;
    }
    copy_dir(&doc_root, &api)?;
    println!("API documentation: docs/book/api/index.html");
    Ok(())
}

/// Write a small landing page that links every rustdoc crate.
fn write_api_index(doc_root: &Path) -> Result<(), String> {
    let mut crates = Vec::new();
    let entries = fs::read_dir(doc_root).map_err(|e| format!("read target/doc: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read target/doc entry: {e}"))?;
        let path = entry.path();
        if path.is_dir() && path.join("index.html").is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name != "src" {
                    crates.push(name.to_string());
                }
            }
        }
    }
    crates.sort();
    let mut html = String::from(
        "<!doctype html><meta charset=\"utf-8\"><title>CentaurOS API</title>\
         <style>body{font-family:system-ui,sans-serif;max-width:52rem;margin:3rem auto;\
         line-height:1.5}h1{font-size:1.6rem}a{color:#0b6bcb}</style>\
         <h1>CentaurOS API documentation</h1>\
         <p>Rustdoc for the kernel and host-testable crates, generated by \
         <code>cargo xtask docs</code>.</p><ul>",
    );
    for krate in crates {
        let _ = writeln!(
            html,
            "<li><a href=\"./{krate}/index.html\">{krate}</a></li>"
        );
    }
    html.push_str("</ul>\n");
    fs::write(doc_root.join("index.html"), html).map_err(|e| format!("write api index: {e}"))?;
    Ok(())
}

/// Recursively copy a directory tree.
fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("create {}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| format!("read {}: {e}", from.display()))? {
        let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
        let source = entry.path();
        let destination = to.join(entry.file_name());
        if source.is_dir() {
            copy_dir(&source, &destination)?;
        } else {
            fs::copy(&source, &destination)
                .map_err(|e| format!("copy {}: {e}", source.display()))?;
        }
    }
    Ok(())
}

/// `linkcheck` — verify every relative Markdown link and `include` directive.
fn linkcheck() -> Result<(), String> {
    let files = linkcheck_files()?;
    let mut headings: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    let mut checked = 0usize;
    for file in &files {
        let text = fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
        checked += check_file_links(file, &text, &mut headings)?;
    }
    println!(
        "link check: {} files, {} links, 0 broken",
        files.len(),
        checked
    );
    Ok(())
}

/// The Markdown files covered by both internal and external link checks.
fn linkcheck_files() -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for directory in ["docs/src", "docs/adr", "docs/security", "docs/design"] {
        collect_markdown(&root().join(directory), &mut files)?;
    }
    for file in [
        "README.md",
        "CHANGELOG.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "CODE_OF_CONDUCT.md",
        "docs/INSTALL.md",
        "docs/benchmarks.md",
    ] {
        let path = root().join(file);
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// `ci-linkcheck-external` — fetch every external Markdown link (weekly job).
///
/// Push CI checks internal links only, so a flaky third-party host cannot fail
/// a pull request. This command is scheduled weekly and on demand.
fn ci_linkcheck_external() -> Result<(), String> {
    let files = linkcheck_files()?;
    let mut sources: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in &files {
        let text = fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
        let mut in_fence = false;
        for (index, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            for url in external_urls(line) {
                sources
                    .entry(url)
                    .or_default()
                    .push(format!("{}:{}", file.display(), index + 1));
            }
        }
    }

    let mut failures = Vec::new();
    for (url, locations) in &sources {
        step(&format!("external link: {url}"));
        let output = Command::new("curl")
            .args([
                "-sS",
                "-L",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "--max-time",
                "20",
                "--retry",
                "2",
                url,
            ])
            .output()
            .map_err(|e| format!("run curl for {url}: {e}"))?;
        let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let ok = output.status.success()
            && code
                .parse::<u16>()
                .map(|value| (200..400).contains(&value))
                .unwrap_or(false);
        if ok {
            println!("  {url}: {code}");
        } else {
            failures.push(format!(
                "{url}: HTTP {} ({}) at {}",
                if code.is_empty() { "?" } else { &code },
                output.status,
                locations.join(", ")
            ));
        }
    }
    if failures.is_empty() {
        println!("external link check: {} URLs, 0 broken", sources.len());
        Ok(())
    } else {
        Err(format!(
            "external link check: {} broken URL(s):\n{}",
            failures.len(),
            failures.join("\n")
        ))
    }
}

/// Extract bare `http(s)` URLs from one Markdown line (links and autolinks).
fn external_urls(line: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = line;
    loop {
        let next = rest
            .find("http://")
            .into_iter()
            .chain(rest.find("https://"))
            .min();
        let Some(position) = next else {
            break;
        };
        let after = &rest[position..];
        let end = after
            .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | '>' | ']' | '"' | '\''))
            .unwrap_or(after.len());
        let url = after[..end]
            .trim_end_matches(['.', ',', ';', ':'])
            .to_string();
        if !url.is_empty() {
            urls.push(url);
        }
        rest = &after[end..];
        if rest.is_empty() {
            break;
        }
    }
    urls
}

/// Recursively collect Markdown files under `directory`.
fn collect_markdown(directory: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !directory.is_dir() {
        return Ok(());
    }
    for entry in
        fs::read_dir(directory).map_err(|e| format!("read {}: {e}", directory.display()))?
    {
        let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
        let path = entry.path();
        if path.is_dir() {
            collect_markdown(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

/// Check one Markdown file, returning the number of links inspected.
fn check_file_links(
    file: &Path,
    text: &str,
    headings: &mut BTreeMap<PathBuf, Vec<String>>,
) -> Result<usize, String> {
    let mut checked = 0usize;
    let mut in_fence = false;
    let mut index = 0usize;
    for line in text.lines() {
        index += 1;
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(rest) = line.trim_start().strip_prefix("{{#include ") {
            let target = rest.trim_end_matches("}}").trim();
            let path = resolve_link(file, target);
            if !path.exists() {
                return Err(format!(
                    "{}:{}: include target not found: {target}",
                    file.display(),
                    index
                ));
            }
            checked += 1;
            continue;
        }
        let mut rest = line;
        while let Some(position) = rest.find("](") {
            let after = &rest[position + 2..];
            let Some(end) = after.find(')') else {
                break;
            };
            let raw = after[..end].trim();
            rest = &after[end + 1..];
            let target = raw
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('<')
                .trim_matches('>');
            if target.is_empty()
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
                || target.starts_with("data:")
            {
                continue;
            }
            let (path_part, anchor) = match target.split_once('#') {
                Some((path, anchor)) => (path, Some(anchor)),
                None => (target, None),
            };
            if path_part.is_empty() {
                // Same-file anchor; the heading check below handles it.
                continue;
            }
            let resolved = resolve_link(file, path_part);
            if !resolved.exists() {
                return Err(format!(
                    "{}:{}: broken link: {target} (resolved to {})",
                    file.display(),
                    index,
                    resolved.display()
                ));
            }
            if let Some(anchor) = anchor {
                if resolved.extension().and_then(|e| e.to_str()) == Some("md") {
                    let slugs = headings
                        .entry(resolved.clone())
                        .or_insert_with(|| heading_slugs(&resolved));
                    if !slugs.iter().any(|slug| slug == anchor) {
                        return Err(format!(
                            "{}:{}: unknown anchor #{anchor} in {}",
                            file.display(),
                            index,
                            resolved.display()
                        ));
                    }
                }
            }
            checked += 1;
        }
    }
    Ok(checked)
}

/// Resolve a relative Markdown link against the file that contains it.
fn resolve_link(file: &Path, target: &str) -> PathBuf {
    let target = target.split(['?', '#']).next().unwrap_or(target);
    let target = target.trim_matches('<').trim_matches('>');
    if target.starts_with('/') {
        root().join(target.trim_start_matches('/'))
    } else {
        file.parent().unwrap_or(&root()).join(target)
    }
}

/// Collect GitHub-style heading anchors from a Markdown file.
fn heading_slugs(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut slugs = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let Some(heading) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let heading = heading.trim_start_matches('#').trim();
        let mut slug = String::new();
        for ch in heading.chars() {
            if ch.is_alphanumeric() {
                slug.extend(ch.to_lowercase());
            } else if ch == ' ' || ch == '-' || ch == '_' {
                slug.push('-');
            }
        }
        while slug.contains("--") {
            slug = slug.replace("--", "-");
        }
        slugs.push(slug.trim_matches('-').to_string());
    }
    slugs
}

/// `release <version>` — build a versioned ISO, checksums, and release notes.
fn release(args: &[String]) -> Result<(), String> {
    let version = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .ok_or("usage: cargo xtask release <version> [--dry-run] [--no-clean] [--skip-qtest]")?
        .trim_start_matches('v')
        .to_string();
    if version.is_empty()
        || !version.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
        || version.split('.').count() != 3
    {
        return Err(format!("version must be X.Y.Z (got `{version}`)"));
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let no_clean = args.iter().any(|arg| arg == "--no-clean");
    let skip_qtest = args.iter().any(|arg| arg == "--skip-qtest");

    if !dry_run && !no_clean {
        step("cargo clean");
        cargo(&["clean"])?;
    }

    let dist = root().join("dist");
    fs::create_dir_all(&dist).map_err(|e| format!("create dist: {e}"))?;
    let iso_name = format!("centaur-os-v{version}-x86_64.iso");
    let iso_path = dist.join(&iso_name);
    step("build release ISO");
    iso(&[
        "--output".to_string(),
        iso_path.to_string_lossy().into_owned(),
    ])?;

    step("checksums");
    let checksum = sha256_file(&iso_path)?;
    let sums = format!("{checksum}  {iso_name}\n");
    fs::write(dist.join("SHA256SUMS"), &sums).map_err(|e| format!("write SHA256SUMS: {e}"))?;

    step("release notes");
    let notes = extract_release_notes(&version)?;
    let notes_path = dist.join("RELEASE_NOTES.md");
    let mut body = format!("# CentaurOS v{version}\n\n");
    body.push_str(&notes);
    body.push_str("\n\n## Artifact\n\n");
    let _ = writeln!(body, "- `{iso_name}`");
    let _ = writeln!(body, "- SHA-256: `{checksum}`");
    let _ = writeln!(
        body,
        "- Toolchain: `{}`",
        fs::read_to_string(root().join("rust-toolchain.toml"))
            .unwrap_or_default()
            .lines()
            .find(|line| line.trim_start().starts_with("channel"))
            .unwrap_or("unknown")
            .trim()
    );
    let _ = writeln!(body, "- Limine: v12.11.1 (pinned tarball)");
    let _ = writeln!(body, "- SOURCE_DATE_EPOCH: `{}`", source_date_epoch());
    fs::write(&notes_path, body).map_err(|e| format!("write release notes: {e}"))?;

    if !skip_qtest {
        // The old `qtest normal` path needs QTEST markers, which a product
        // image deliberately does not contain. P0.3 adds `product-boot`; until
        // then the release gate is the compile-time product check.
        step("product-check (release boot test lands in P0.3)");
        product_check()?;
    }

    println!("release {version}:");
    println!("  {}", iso_path.display());
    println!("  {}", dist.join("SHA256SUMS").display());
    println!("  {}", notes_path.display());
    Ok(())
}

/// Compute a file's SHA-256 with the system `sha256sum`.
fn sha256_file(path: &Path) -> Result<String, String> {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("run sha256sum: {e}"))?;
    if !output.status.success() {
        return Err(format!("sha256sum failed for {}", path.display()));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|e| format!("sha256sum output is not UTF-8: {e}"))?;
    text.split_whitespace()
        .next()
        .map(str::to_string)
        .ok_or_else(|| "sha256sum produced no hash".to_string())
}

/// Extract the `## [version] - date` section from `CHANGELOG.md`.
fn extract_release_notes(version: &str) -> Result<String, String> {
    let path = root().join("CHANGELOG.md");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let marker = format!("## [{version}]");
    let start = text
        .find(&marker)
        .ok_or_else(|| format!("CHANGELOG.md has no `{marker}` section for release {version}"))?;
    let rest = &text[start + marker.len()..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    let section = &rest[..end];
    let body = section.trim_start_matches([' ', '-']).trim();
    if body.is_empty() {
        return Err(format!("release {version} has an empty CHANGELOG section"));
    }
    Ok(format!("{}{}", marker, section).trim().to_string())
}

/// `symbolize [--debug|--release] [--elf PATH] <addr>...` — resolve return
/// addresses from a panic backtrace against the kernel ELF.
fn symbolize(args: &[String]) -> Result<(), String> {
    let mut use_debug = false;
    let mut exact = false;
    let mut elf_override: Option<PathBuf> = None;
    let mut addresses: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--debug" => use_debug = true,
            "--release" => use_debug = false,
            "--exact" => exact = true,
            "--elf" => {
                index += 1;
                let path = args
                    .get(index)
                    .ok_or_else(|| "--elf requires a path".to_string())?;
                elf_override = Some(PathBuf::from(path));
            }
            other => addresses.push(other.to_string()),
        }
        index += 1;
    }
    if addresses.is_empty() {
        return Err(
            "usage: cargo xtask symbolize [--debug|--release] [--exact] [--elf PATH] <addr>..."
                .to_string(),
        );
    }

    let elf = match elf_override {
        Some(path) => path,
        None => default_kernel_elf(use_debug)?,
    };
    if !elf.is_file() {
        return Err(format!("kernel ELF not found: {}", elf.display()));
    }
    let parsed: Vec<String> = addresses
        .iter()
        .map(|address| parse_address(address))
        .map(|result| {
            result.map(|value| {
                // A backtrace stores the address *after* the call instruction.
                // Bias by one so line tables point at the call site rather
                // than the next statement.
                let value = if exact {
                    value
                } else {
                    value.saturating_sub(1)
                };
                format!("0x{value:016x}")
            })
        })
        .collect::<Result<_, _>>()?;
    let tool = find_symbolizer()?;

    step(&format!("symbolize ({})", elf.display()));
    match tool {
        Symbolizer::Llvm(path) => {
            let mut cmd = Command::new(path);
            cmd.arg(format!("--obj={}", elf.display()))
                .arg("--functions=linkage")
                .arg("--inlines")
                .arg("--demangle")
                .args(&parsed)
                .current_dir(root());
            run_command(&mut cmd)
        }
        Symbolizer::Addr2Line(path) => {
            let mut cmd = Command::new(path);
            cmd.arg("-Cfipe")
                .arg(&elf)
                .args(&parsed)
                .current_dir(root());
            run_command(&mut cmd)
        }
    }
}

/// Choose the kernel ELF to symbolize.
fn default_kernel_elf(use_debug: bool) -> Result<PathBuf, String> {
    let base = root().join("target/x86_64-centaur-kernel");
    let debug = base.join("debug").join(KERNEL_BIN);
    let release = base.join("release").join(KERNEL_BIN);
    if use_debug {
        return Ok(debug);
    }
    if release.is_file() {
        Ok(release)
    } else if debug.is_file() {
        Ok(debug)
    } else {
        Err("no kernel ELF found; run `cargo xtask build` or `cargo xtask iso` first".to_string())
    }
}

/// Parse a user-supplied hexadecimal address.
fn parse_address(input: &str) -> Result<u64, String> {
    let trimmed = input.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u64::from_str_radix(hex, 16).map_err(|_| format!("invalid hexadecimal address: {input}"))
}

/// A symbolizer binary and the command-line dialect it understands.
enum Symbolizer {
    /// `llvm-symbolizer`
    Llvm(PathBuf),
    /// GNU or LLVM `addr2line`
    Addr2Line(PathBuf),
}

/// Locate `llvm-symbolizer` (preferred) or `addr2line`.
fn find_symbolizer() -> Result<Symbolizer, String> {
    if let Ok(path) = env::var("LLVM_SYMBOLIZER") {
        if !path.is_empty() && Path::new(&path).is_file() {
            return Ok(Symbolizer::Llvm(PathBuf::from(path)));
        }
    }
    if let Ok(path) = env::var("ADDR2LINE") {
        if !path.is_empty() && Path::new(&path).is_file() {
            return Ok(Symbolizer::Addr2Line(PathBuf::from(path)));
        }
    }
    if let Some(sysroot) = rustc_sysroot() {
        if let Some(host) = rustc_host() {
            let bin = PathBuf::from(sysroot)
                .join("lib/rustlib")
                .join(host)
                .join("bin");
            let llvm = bin.join("llvm-symbolizer");
            if llvm.is_file() {
                return Ok(Symbolizer::Llvm(llvm));
            }
            let addr2line = bin.join("llvm-addr2line");
            if addr2line.is_file() {
                return Ok(Symbolizer::Addr2Line(addr2line));
            }
        }
    }
    for name in ["llvm-symbolizer", "llvm-addr2line", "addr2line"] {
        if let Some(path) = find_in_path(name) {
            if name == "addr2line" || name == "llvm-addr2line" {
                return Ok(Symbolizer::Addr2Line(path));
            }
            return Ok(Symbolizer::Llvm(path));
        }
    }
    Err(
        "no symbolizer found; install the llvm-tools-preview component or set LLVM_SYMBOLIZER"
            .to_string(),
    )
}

/// Ask rustc for its sysroot.
fn rustc_sysroot() -> Option<String> {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
}

/// Ask rustc for its host triple (the `host: ...` line of `rustc -vV`).
fn rustc_host() -> Option<String> {
    let output = Command::new("rustc").arg("-vV").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|host| host.trim().to_string())
}

/// Search `PATH` for a file named `name`.
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Run a command, converting a non-zero exit into an error.
fn run_command(cmd: &mut Command) -> Result<(), String> {
    let program = cmd.get_program().to_os_string();
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run {program:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("symbolizer exited with status {status}"))
    }
}

/// Build the base `qemu-system-x86_64` invocation (q35, 512M, serial on stdio).
fn qemu_command(config: &RunConfig, monitor: Option<&str>) -> Result<Command, String> {
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.arg("-M")
        .arg("q35")
        .arg("-m")
        .arg(format!("{}M", config.memory_mb))
        .arg("-cdrom")
        .arg(current_iso())
        .arg("-boot")
        .arg("d")
        .arg("-serial")
        .arg("stdio")
        .arg("-monitor")
        .arg(monitor.unwrap_or("none"))
        .arg("-no-reboot")
        .arg("-smp")
        .arg(config.smp.to_string());
    if config.headless {
        cmd.arg("-display").arg("none");
    }
    if config.gdb {
        cmd.arg("-s").arg("-S");
    }
    if let Some(cpu) = &config.cpu {
        cmd.arg("-cpu").arg(cpu);
    }
    cmd.arg("-accel").arg(config.accel.qemu_spec());
    if !config.bios {
        let discovery = firmware::discover();
        let Some(firmware) = discovery.firmware else {
            return Err(discovery.failure_message());
        };
        let vars_copy = root().join(ISO_ROOT).join("OVMF_VARS.fd");
        fs::copy(&firmware.vars, &vars_copy)
            .map_err(|e| format!("copy OVMF vars {}: {e}", firmware.vars.display()))?;
        cmd.arg("-drive")
            .arg(format!(
                "if=pflash,format={},readonly=on,file={}",
                firmware.code_format,
                firmware.code.display()
            ))
            .arg("-drive")
            .arg(format!(
                "if=pflash,format={},file={}",
                firmware.vars_format,
                vars_copy.display()
            ));
    }
    cmd.current_dir(root());
    Ok(cmd)
}

#[cfg(test)]
mod bench_schema {
    use super::*;

    /// Generated benchmark output must not drift silently. The fixture input
    /// and both expected documents are plain text so a reviewer can diff them.
    #[test]
    fn bench_schema_generators_match_fixture() {
        let directory = root().join("tests/fixtures");
        let input = fs::read_to_string(directory.join("bench_input.txt"))
            .expect("read tests/fixtures/bench_input.txt");
        let update = env::var_os("CENTAUR_UPDATE_FIXTURES").is_some();

        let mut runs = 1usize;
        let mut kvm = false;
        let mut cpu_model = String::new();
        let mut qemu = String::new();
        let mut date = 0u64;
        let mut host_boot_ms = Vec::new();
        let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for line in input.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=').expect("fixture line is key=value");
            let value = value.trim();
            match key.trim() {
                "runs" => runs = value.parse().expect("runs is a number"),
                "kvm" => kvm = value.parse().expect("kvm is a boolean"),
                "cpu_model" => cpu_model = value.to_string(),
                "qemu" => qemu = value.to_string(),
                "date" => date = value.parse().expect("date is a number"),
                "host_boot_ms" => {
                    host_boot_ms = value
                        .split(',')
                        .map(|item| item.trim().parse().expect("host_boot_ms is numeric"))
                        .collect();
                }
                other => {
                    samples.insert(
                        other.to_string(),
                        value
                            .split(',')
                            .map(|item| item.trim().parse().expect("sample is numeric"))
                            .collect(),
                    );
                }
            }
        }

        let json = render_bench_json(&samples, &host_boot_ms, runs, kvm, &cpu_model, &qemu);
        let markdown =
            render_bench_markdown_at(&samples, &host_boot_ms, runs, kvm, &cpu_model, &qemu, date);

        if update {
            fs::create_dir_all(&directory).expect("create fixture directory");
            fs::write(directory.join("bench_expected.json"), &json).expect("write JSON fixture");
            fs::write(directory.join("bench_expected.md"), &markdown)
                .expect("write markdown fixture");
            return;
        }

        let expected_json = fs::read_to_string(directory.join("bench_expected.json"))
            .expect("read tests/fixtures/bench_expected.json");
        let expected_markdown = fs::read_to_string(directory.join("bench_expected.md"))
            .expect("read tests/fixtures/bench_expected.md");
        assert_eq!(
            json, expected_json,
            "bench JSON generator changed; update tests/fixtures/bench_expected.json with \
             CENTAUR_UPDATE_FIXTURES=1 cargo test -p xtask bench_schema"
        );
        assert_eq!(
            markdown, expected_markdown,
            "bench markdown generator changed; update tests/fixtures/bench_expected.md with \
             CENTAUR_UPDATE_FIXTURES=1 cargo test -p xtask bench_schema"
        );
    }
}

#[cfg(test)]
mod ci_unit_tests {
    use super::*;

    #[test]
    fn external_urls_stops_at_markdown_punctuation() {
        let urls = external_urls(
            "see [the docs](https://example.com/a?b=c#d) and <http://example.org/x>.",
        );
        assert_eq!(
            urls,
            vec![
                "https://example.com/a?b=c#d".to_string(),
                "http://example.org/x".to_string(),
            ]
        );
    }

    #[test]
    fn doctor_jobs_require_the_right_tools() {
        assert_eq!(doctor_requirements("check").unwrap(), Vec::<&str>::new());
        assert!(doctor_requirements("qtest-core")
            .unwrap()
            .contains(&"firmware"));
        assert!(doctor_requirements("docs").unwrap().contains(&"mdbook"));
        assert!(doctor_requirements("not-a-job").is_err());
    }

    #[test]
    fn ci_core_list_is_within_budget() {
        let cases = read_ci_core_cases().unwrap();
        assert!(!cases.is_empty());
        assert!(cases.len() <= 14);
        for case in &cases {
            assert!(case.timeout_secs > 0);
            assert!(case.smp > 0);
            assert!(case_function(&case.name).is_some());
        }
    }
}
