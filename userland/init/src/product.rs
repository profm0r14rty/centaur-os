//! Product PID 1.
//!
//! Reads `/etc/boot.toml`, applies the console targets, starts the log service
//! and configured services, then runs the interactive shell on the input
//! capability. The shell is restarted when it exits. `shutdown` and `reboot`
//! are ordinary syscalls issued by the shell utilities, so they leave this loop
//! by powering the machine off or resetting it.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_abi::{
    CapTransfer, BOOTSTRAP_ROOT_HANDLE, IPC_INFINITE, RIGHT_READ, RIGHT_SIGNAL, RIGHT_WRITE,
};
use centaur_bootcfg::{parse, BootConfig, Service};
use centaurlib::fs::File;
use centaurlib::{println, proc, sys};

/// Build identifier injected by xtask (`<short-hash> <date>`).
const BUILD_ID: &str = env!("CENTAUR_BUILD_ID");

/// Signal handles inherited by the product shell.
#[derive(Clone, Copy)]
struct PowerSignals {
    shutdown: u64,
    reboot: u64,
}

static SHUTDOWN_SIGNAL: AtomicU64 = AtomicU64::new(0);
static REBOOT_SIGNAL: AtomicU64 = AtomicU64::new(0);

/// Run the product boot path.
pub fn run() -> ! {
    let root = BOOTSTRAP_ROOT_HANDLE;
    let config = load_config(root);

    let mut serial = config.console.serial;
    let framebuffer = config.console.framebuffer;
    if !serial && !framebuffer {
        println!("init: /etc/boot.toml disables both consoles; keeping serial");
        serial = true;
    }
    let _ = sys::set_console(serial, framebuffer);

    if !config.shell.autologin {
        // A login prompt is Phase 18 work. Starting the shell is still better
        // than an unusable product image.
        println!("init: autologin is the only mode until Phase 18");
    }

    // The network capability is inherited by services that ask for it.
    let net = match sys::net_acquire() {
        handle if handle >= 0 => handle as u64,
        _ => 0,
    };

    let log = start_log_service(root);
    start_services(root, &config.services, log, net);

    let signals = start_power_monitors();
    shell_loop(root, &config, signals);
}

/// Create the shutdown/reboot signals and start one PID-1 thread per signal.
fn start_power_monitors() -> PowerSignals {
    let shutdown = sys::signal_create();
    let reboot = sys::signal_create();
    let signals = PowerSignals {
        shutdown: if shutdown >= 0 { shutdown as u64 } else { 0 },
        reboot: if reboot >= 0 { reboot as u64 } else { 0 },
    };
    if signals.shutdown != 0 {
        SHUTDOWN_SIGNAL.store(signals.shutdown, Ordering::Release);
        if centaurlib::thread::spawn(shutdown_monitor).is_err() {
            println!("init: cannot start shutdown monitor");
        }
    }
    if signals.reboot != 0 {
        REBOOT_SIGNAL.store(signals.reboot, Ordering::Release);
        if centaurlib::thread::spawn(reboot_monitor).is_err() {
            println!("init: cannot start reboot monitor");
        }
    }
    signals
}

extern "C" fn shutdown_monitor() {
    let signal = SHUTDOWN_SIGNAL.load(Ordering::Acquire);
    loop {
        let _ = sys::signal_wait(signal, IPC_INFINITE);
        let _ = sys::sync();
        let _ = sys::shutdown();
        sys::sleep_ns(1_000_000_000);
    }
}

extern "C" fn reboot_monitor() {
    let signal = REBOOT_SIGNAL.load(Ordering::Acquire);
    loop {
        let _ = sys::signal_wait(signal, IPC_INFINITE);
        let _ = sys::sync();
        let _ = sys::reboot();
        sys::sleep_ns(1_000_000_000);
    }
}

/// Read and parse `/etc/boot.toml`, falling back to defaults on any error.
fn load_config(root: u64) -> BootConfig {
    let path = "etc/boot.toml";
    let Ok(file) = File::open(root, path) else {
        println!("init: /etc/boot.toml missing; using defaults");
        return BootConfig::default();
    };
    let Ok(data) = file.read_to_end(64 * 1024) else {
        println!("init: cannot read /etc/boot.toml; using defaults");
        return BootConfig::default();
    };
    let Ok(text) = core::str::from_utf8(&data) else {
        println!("init: /etc/boot.toml is not UTF-8; using defaults");
        return BootConfig::default();
    };
    match parse(text) {
        Ok(config) => config,
        Err(error) => {
            println!("init: /etc/boot.toml: {error}; using defaults");
            BootConfig::default()
        }
    }
}

/// Create the log channel and start `/bin/logd`. Returns the channel endpoint
/// that services write to, or `None` when the log service is unavailable.
fn start_log_service(root: u64) -> Option<u64> {
    let mut endpoints = [0u64; 2];
    if sys::channel_create(&mut endpoints) < 0 {
        println!("init: log service: channel_create failed");
        return None;
    }
    let (child, keep) = (endpoints[0], endpoints[1]);
    let caps = [CapTransfer {
        handle: child,
        rights: RIGHT_READ | RIGHT_WRITE,
    }];
    let handle = String::from("0");
    let env = [("CENTAUR_LOGD", handle.as_str())];
    match proc::spawn(root, "bin/logd", &["logd"], &env, &caps) {
        Ok(logd) => {
            println!("init: log service pid={}", logd.pid);
            let _ = sys::cap_drop(child);
            Some(keep)
        }
        Err(error) => {
            println!("init: cannot start logd: {error}");
            let _ = sys::cap_drop(child);
            let _ = sys::cap_drop(keep);
            None
        }
    }
}

/// Start every configured service without waiting for it to exit.
fn start_services(root: u64, services: &[Service], log: Option<u64>, net: u64) {
    for service in services {
        let path = service.path.trim_start_matches('/');
        let args: Vec<&str> = service.args.iter().map(String::as_str).collect();
        match spawn_service(root, service, path, &args, log, net) {
            Some(child) => println!("init: service {} pid={}", service.name, child.pid),
            None => println!("init: service {} failed to start", service.name),
        }
    }
}

/// Spawn one service with the log endpoint (when present), the root capability,
/// and an optional network capability.
fn spawn_service(
    root: u64,
    service: &Service,
    path: &str,
    args: &[&str],
    log: Option<u64>,
    net: u64,
) -> Option<proc::Child> {
    let mut caps = Vec::new();
    let log_index = String::from("0");
    let root_index = if log.is_some() { "1" } else { "0" };
    let mut env: Vec<(&str, &str)> = Vec::new();
    if let Some(log) = log {
        caps.push(CapTransfer {
            handle: log,
            rights: RIGHT_READ | RIGHT_WRITE,
        });
        env.push(("CENTAUR_LOG", log_index.as_str()));
    }
    caps.push(CapTransfer {
        handle: root,
        rights: RIGHT_READ | RIGHT_WRITE,
    });
    env.push(("CENTAUR_ROOT", root_index));

    let net_index = String::from(caps.len().to_string());
    if service.net && net != 0 {
        caps.push(CapTransfer {
            handle: net,
            rights: RIGHT_READ
                | centaur_abi::RIGHT_CONNECT
                | centaur_abi::RIGHT_ACCEPT
                | centaur_abi::RIGHT_BIND
                | centaur_abi::RIGHT_LISTEN
                | centaur_abi::RIGHT_SEND
                | centaur_abi::RIGHT_RECV,
        });
        env.push(("CENTAUR_NET", net_index.as_str()));
    }

    proc::spawn(root, path, args, &env, &caps).ok()
}

/// Run the shell, restarting it after it exits.
fn shell_loop(root: u64, config: &BootConfig, signals: PowerSignals) -> ! {
    loop {
        match start_shell(root, &config.shell.path, signals) {
            Some(child) => {
                let status = child.wait().unwrap_or(-1);
                println!("init: shell exited status={status}");
                if !config.shell.restart {
                    println!("init: shell restart disabled by /etc/boot.toml");
                    loop {
                        sys::sleep_ns(1_000_000_000);
                    }
                }
            }
            None => println!("init: shell is not available yet"),
        }
        // A short pause keeps a broken shell from spinning the CPU.
        sys::sleep_ns(250_000_000);
    }
}

/// Spawn the interactive shell with the input capability and the program-spawn
/// allowlist, but without a log channel so the first prompt reaches the console
/// synchronously.
fn start_shell(root: u64, path: &str, signals: PowerSignals) -> Option<proc::Child> {
    let Some(input) = find_input() else {
        println!("init: no input capability; shell cannot start");
        return None;
    };
    let mut caps = alloc::vec![
        CapTransfer {
            handle: root,
            rights: RIGHT_READ | RIGHT_WRITE,
        },
        CapTransfer {
            handle: input,
            rights: RIGHT_READ | centaur_abi::RIGHT_WAIT,
        },
    ];
    let root_index = String::from("0");
    let input_index = String::from("1");
    let mut env = alloc::vec![
        ("CENTAUR_ROOT", root_index.as_str()),
        ("CENTAUR_INPUT", input_index.as_str()),
        ("CENTAUR_NAME", "shell"),
        ("CENTAUR_BANNER", "1"),
        ("CENTAUR_BUILD_ID", BUILD_ID),
    ];

    let mut spawn_index = String::new();
    if let Some(spawn_cap) = acquire_spawn_cap(root, "bin/") {
        spawn_index = String::from(caps.len().to_string());
        caps.push(CapTransfer {
            handle: spawn_cap,
            rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
        });
        env.push(("CENTAUR_SPAWN", spawn_index.as_str()));
    }

    let mut shutdown_index = String::new();
    if signals.shutdown != 0 {
        shutdown_index = String::from(caps.len().to_string());
        caps.push(CapTransfer {
            handle: signals.shutdown,
            rights: RIGHT_SIGNAL,
        });
        env.push(("CENTAUR_SHUTDOWN_SIGNAL", shutdown_index.as_str()));
    }

    let mut reboot_index = String::new();
    if signals.reboot != 0 {
        reboot_index = String::from(caps.len().to_string());
        caps.push(CapTransfer {
            handle: signals.reboot,
            rights: RIGHT_SIGNAL,
        });
        env.push(("CENTAUR_REBOOT_SIGNAL", reboot_index.as_str()));
    }

    // Keep the dynamically built index strings alive through the spawn call.
    let _ = (&spawn_index, &shutdown_index, &reboot_index);
    let path = path.trim_start_matches('/');
    proc::spawn(root, path, &["shell"], &env, &caps).ok()
}

/// Acquire a program-spawn allowlist capability for `/bin`.
fn acquire_spawn_cap(root: u64, programs: &str) -> Option<u64> {
    let handle = sys::spawn_acquire(root, programs.as_bytes());
    if handle >= 0 {
        Some(handle as u64)
    } else {
        println!("init: spawn capability failed ({handle})");
        None
    }
}

/// Find the input-device capability by scanning the handle table.
fn find_input() -> Option<u64> {
    for handle in 0..32u64 {
        let info = sys::cap_info(handle);
        if info >= 0 && (info as u32) == centaur_abi::KIND_INPUT {
            return Some(handle);
        }
    }
    None
}
