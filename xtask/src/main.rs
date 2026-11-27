//! CentaurOS build/test/run tooling.
//!
//! `xtask` is a thin, dependency-free wrapper around `cargo`, `xorriso`,
//! `limine`, and `qemu-system-x86_64`. It exists so the kernel (which needs a
//! custom target, `-Zbuild-std`, and a bespoke ISO layout) can be built and
//! exercised with a single, well-known set of commands.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Name of the custom target JSON, relative to the workspace root.
const KERNEL_TARGET: &str = "targets/x86_64-centaur-kernel.json";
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

/// QEMU configuration shared by `run` and `qtest`.
struct RunConfig {
    bios: bool,
    headless: bool,
    gdb: bool,
    smp: u32,
    kvm: bool,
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
fn kernel(subcommand: &str, extra: &[&str]) -> Result<(), String> {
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
    args.extend(extra.iter().map(|s| s.to_string()));
    run_owned("cargo", &args)
}

/// Print a step banner so gate output is easy to skim.
fn step(name: &str) {
    println!("=== {name} ===");
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Err(e) = dispatch(&args) {
        eprintln!("xtask error: {e}");
        std::process::exit(1);
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("build") => build(&args[1..]),
        Some("fmt") => fmt(),
        Some("clippy") => clippy(),
        Some("test") => test(),
        Some("check") => check(),
        Some("iso") => iso(),
        Some("run") => run_qemu(&args[1..]),
        Some("qtest") => qtest(),
        _ => {
            eprintln!("usage: cargo xtask <build|fmt|clippy|test|check|iso|run|qtest>");
            Err("unknown or missing subcommand".to_string())
        }
    }
}

/// `build [--release]` — build the kernel ELF.
fn build(args: &[String]) -> Result<(), String> {
    let release = args.iter().any(|a| a == "--release");
    step("build kernel");
    kernel("build", if release { &["--release"] } else { &[] })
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
    step("clippy (kernel)");
    kernel("clippy", &["--", "-D", "warnings"])
}

/// `test` — run host unit tests (workspace default members).
fn test() -> Result<(), String> {
    step("test (host)");
    cargo(&["test"])
}

/// `check` — formatting, clippy, host tests, and a kernel build.
fn check() -> Result<(), String> {
    step("fmt --check");
    cargo(&["fmt", "--all", "--", "--check"])?;
    step("clippy (host)");
    cargo(&["clippy", "--all-targets", "--", "-D", "warnings"])?;
    step("clippy (kernel)");
    kernel("clippy", &["--", "-D", "warnings"])?;
    step("test (host)");
    cargo(&["test"])?;
    step("build (kernel)");
    kernel("build", &[])?;
    Ok(())
}

/// `iso` — build the kernel and assemble a hybrid BIOS+UEFI ISO.
fn iso() -> Result<(), String> {
    step("build kernel (release)");
    kernel("build", &["--release"])?;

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

    fs::copy(
        root.join("boot/limine.conf"),
        iso_root.join("boot/limine.conf"),
    )
    .map_err(|e| format!("copy limine.conf: {e}"))?;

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
    run(
        "xorriso",
        &[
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
            ISO_OUTPUT,
        ],
    )?;

    step("limine bios-install");
    run("limine", &["bios-install", ISO_OUTPUT])?;

    Ok(())
}

/// `run [--bios] [--headless] [--gdb] [--smp N] [--kvm|--no-kvm]` — boot the ISO
/// under QEMU (UEFI by default), wiring the serial port to stdio.
fn run_qemu(args: &[String]) -> Result<(), String> {
    let mut config = RunConfig {
        bios: false,
        headless: false,
        gdb: false,
        smp: 1,
        kvm: Path::new("/dev/kvm").exists(),
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bios" => config.bios = true,
            "--headless" => config.headless = true,
            "--gdb" => config.gdb = true,
            "--kvm" => config.kvm = true,
            "--no-kvm" => config.kvm = false,
            "--smp" => {
                i += 1;
                config.smp = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .ok_or("--smp requires a numeric argument")?;
            }
            other => return Err(format!("unknown `run` flag: {other}")),
        }
        i += 1;
    }

    iso()?;
    step("run");
    let mut cmd = qemu_command(&config)?;
    let status = cmd.status().map_err(|e| format!("run QEMU: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("QEMU exited with status {status}"))
    }
}

/// `qtest` — boot headless, read the serial marker, and expect QEMU exit 33.
fn qtest() -> Result<(), String> {
    iso()?;
    step("qtest (headless UEFI, TCG)");
    let config = RunConfig {
        bios: false,
        headless: true,
        gdb: false,
        smp: 1,
        kvm: false,
    };
    let mut cmd = qemu_command(&config)?;
    cmd.arg("-device")
        .arg("isa-debug-exit,iobase=0xf4,iosize=0x04");

    let log = root().join(ISO_ROOT).join("qtest.log");
    let log_file = fs::File::create(&log).map_err(|e| format!("create qtest log: {e}"))?;

    let mut child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn QEMU: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().map_err(|e| format!("wait QEMU: {e}"))? {
            Some(s) => break s,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("qtest timed out after 30 s".to_string());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };

    let output = fs::read_to_string(&log).map_err(|e| format!("read qtest log: {e}"))?;
    if !output.contains("QTEST: boot ok") {
        return Err(format!(
            "marker 'QTEST: boot ok' not found in serial output:\n{output}"
        ));
    }
    if status.code() != Some(33) {
        return Err(format!("expected QEMU exit code 33, got {status}"));
    }
    println!("qtest passed: marker seen, QEMU exited with code 33");
    Ok(())
}

/// Build the base `qemu-system-x86_64` invocation (q35, 512M, serial on stdio).
fn qemu_command(config: &RunConfig) -> Result<Command, String> {
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.arg("-M")
        .arg("q35")
        .arg("-m")
        .arg("512M")
        .arg("-cdrom")
        .arg(ISO_OUTPUT)
        .arg("-boot")
        .arg("d")
        .arg("-serial")
        .arg("stdio")
        .arg("-monitor")
        .arg("none")
        .arg("-no-reboot")
        .arg("-smp")
        .arg(config.smp.to_string());
    if config.headless {
        cmd.arg("-display").arg("none");
    }
    if config.gdb {
        cmd.arg("-s").arg("-S");
    }
    if config.kvm {
        cmd.arg("-enable-kvm");
    } else {
        cmd.arg("-accel").arg("tcg");
    }
    if !config.bios {
        let (code, vars) = find_ovmf()?;
        let vars_copy = root().join(ISO_ROOT).join("OVMF_VARS.fd");
        fs::copy(&vars, &vars_copy).map_err(|e| format!("copy OVMF vars: {e}"))?;
        cmd.arg("-drive")
            .arg(format!(
                "if=pflash,format=raw,readonly=on,file={}",
                code.display()
            ))
            .arg("-drive")
            .arg(format!("if=pflash,format=raw,file={}", vars_copy.display()));
    }
    cmd.current_dir(root());
    Ok(cmd)
}

/// Probe known locations for OVMF firmware, returning `(code, vars)` paths.
fn find_ovmf() -> Result<(PathBuf, PathBuf), String> {
    const CODE: &[&str] = &[
        "/usr/share/edk2/x64/OVMF_CODE.fd",
        "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
        "/usr/share/OVMF/OVMF_CODE.fd",
        "/usr/share/OVMF/OVMF_CODE.4m.fd",
        "/usr/share/edk2-ovmf/OVMF_CODE.fd",
        "/usr/share/ovmf/OVMF.fd",
        "/usr/share/qemu/OVMF.fd",
    ];
    const VARS: &[&str] = &[
        "/usr/share/edk2/x64/OVMF_VARS.fd",
        "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
        "/usr/share/OVMF/OVMF_VARS.fd",
        "/usr/share/OVMF/OVMF_VARS.4m.fd",
        "/usr/share/edk2-ovmf/OVMF_VARS.fd",
    ];
    let code = CODE
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .ok_or("no OVMF firmware (OVMF_CODE.fd) found in known paths")?;
    let vars = VARS
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .ok_or("no OVMF vars (OVMF_VARS.fd) found in known paths")?;
    Ok((code, vars))
}
