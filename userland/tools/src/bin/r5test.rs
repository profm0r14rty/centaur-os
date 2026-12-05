//! Phase R5 userland checks: subtree capabilities, revocation, a scoped spawn
//! capability, and a scoped network capability.
//!
//! Init supplies the handles through the environment so the same binary can be
//! run once per scope. Each mode prints one `QTEST: r5 ...` line.

#![no_std]
#![no_main]

use centaur_abi::{ChannelHandle, OPEN_READ, RIGHT_DUP, RIGHT_READ, RIGHT_WRITE};
use centaur_net::Ipv4Addr;
use centaurlib::{args, exit, println, proc, sys};

fn root() -> u64 {
    args::env_u64("CENTAUR_ROOT").unwrap_or(0)
}

fn caps() -> bool {
    let root = root();
    let mut failures = 0u32;
    let file = match centaurlib::fs::File::open_at(root, b"hello.txt", OPEN_READ, RIGHT_READ) {
        Ok(file) => file,
        Err(error) => {
            println!("QTEST: r5 caps FAILED open hello: {error}");
            return false;
        }
    };
    let mut buffer = [0u8; 32];
    if file.read(&mut buffer).is_err() {
        failures |= 1 << 0;
    }
    if centaurlib::fs::File::open_at(root, b"../bin/init", OPEN_READ, RIGHT_READ).is_ok() {
        failures |= 1 << 1;
    }
    if centaurlib::fs::File::open_at(root, b"//hello.txt", OPEN_READ, RIGHT_READ).is_err() {
        failures |= 1 << 2;
    }
    if centaurlib::fs::File::open_at(root, b"///../etc/passwd", OPEN_READ, RIGHT_READ).is_ok() {
        failures |= 1 << 3;
    }

    // A capability that crosses a channel keeps the original subtree root.
    let mut endpoints = [0u64; 2];
    if sys::channel_create(&mut endpoints) < 0 {
        failures |= 1 << 4;
    }
    let duplicate = sys::cap_dup(
        root,
        RIGHT_READ | RIGHT_WRITE | RIGHT_DUP | centaur_abi::RIGHT_TRANSFER,
    );
    if duplicate < 0 {
        failures |= 1 << 5;
    }
    let moved = ChannelHandle {
        handle: duplicate as u64,
        rights: RIGHT_READ | RIGHT_WRITE,
    };
    if sys::channel_send(endpoints[0], b"cap", &[moved], 0) < 0 {
        failures |= 1 << 6;
    }
    let mut received = [0u64; 1];
    if sys::channel_recv(endpoints[1], &mut buffer, &mut received, 0) != 3 {
        failures |= 1 << 7;
    }
    if centaurlib::fs::File::open_at(received[0], b"hello.txt", OPEN_READ, RIGHT_READ).is_err() {
        failures |= 1 << 8;
    }
    if centaurlib::fs::File::open_at(received[0], b"../bin/init", OPEN_READ, RIGHT_READ).is_ok() {
        failures |= 1 << 9;
    }
    // Rename out of the subtree is rejected because the destination path is
    // resolved against the same bounded capability.
    if sys::rename(root, b"hello.txt", root, b"../escaped") >= 0 {
        failures |= 1 << 10;
    }
    if sys::rename(root, b"hello.txt", root, b"hello2.txt") < 0 {
        failures |= 1 << 11;
    }
    if sys::rename(root, b"hello2.txt", root, b"hello.txt") < 0 {
        failures |= 1 << 12;
    }
    let ok = failures == 0;
    println!("QTEST: r5 caps ok={ok} failures={failures:#x}");
    ok
}

fn revoke() -> bool {
    let root = root();
    let original = centaurlib::fs::File::open_at(
        root,
        b"hello.txt",
        OPEN_READ,
        RIGHT_READ | RIGHT_DUP | centaur_abi::RIGHT_TRANSFER,
    );
    let unrelated = centaurlib::fs::File::open_at(root, b"hello.txt", OPEN_READ, RIGHT_READ);
    let (Ok(original), Ok(unrelated)) = (original, unrelated) else {
        println!("QTEST: r5 revoke FAILED open");
        return false;
    };
    let duplicate = sys::cap_dup(
        original.handle(),
        RIGHT_READ | RIGHT_DUP | centaur_abi::RIGHT_TRANSFER,
    );
    if duplicate < 0 {
        println!("QTEST: r5 revoke FAILED dup");
        return false;
    }
    let mut endpoints = [0u64; 2];
    let mut buffer = [0u8; 8];
    let mut received = [0u64; 1];
    let mut ok = sys::channel_create(&mut endpoints) >= 0;
    let moved = ChannelHandle {
        handle: duplicate as u64,
        rights: RIGHT_READ,
    };
    ok &= sys::channel_send(endpoints[0], b"r", &[moved], 0) >= 0;
    ok &= sys::channel_recv(endpoints[1], &mut buffer, &mut received, 0) == 1;
    ok &= sys::cap_revoke(original.handle()) >= 0;
    let mut scratch = [0u8; 8];
    ok &= sys::read(original.handle(), &mut scratch) < 0;
    ok &= sys::read(received[0], &mut scratch) < 0;
    ok &= sys::cap_info(original.handle()) < 0;
    ok &= sys::read(unrelated.handle(), &mut scratch) >= 0;
    println!("QTEST: r5 revoke ok={ok}");
    ok
}

fn spawn() -> bool {
    let root = root();
    let cap = args::env_u64("CENTAUR_SPAWN").unwrap_or(0);
    let allowed = proc::spawn_with_cap(
        root,
        "bin/echo",
        &["echo", "r5-spawn-allowed"],
        &[],
        &[],
        cap,
        "bin/echo",
    );
    let mut ok = match allowed {
        Ok(child) => child.wait().is_ok_and(|status| status == 0),
        Err(_) => false,
    };
    // The same capability must refuse a different program before it loads it.
    ok &= proc::spawn_with_cap(
        root,
        "bin/cat",
        &["cat", "etc/hello.txt"],
        &[],
        &[],
        cap,
        "bin/cat",
    )
    .is_err();
    // No capability means no spawn at all.
    ok &= proc::spawn(root, "bin/echo", &["echo", "denied"], &[], &[]).is_err();
    println!("QTEST: r5 spawn ok={ok}");
    ok
}

fn net() -> bool {
    let net = args::env_u64("CENTAUR_NET").unwrap_or(0);
    let socket = sys::socket_create(net, centaur_abi::SOCKET_KIND_TCP);
    if socket < 0 {
        println!("QTEST: r5 net FAILED create");
        return false;
    }
    let socket = socket as u64;
    let address = Ipv4Addr::new([10, 0, 2, 2]).to_u32();
    let denied = sys::socket_connect(socket, address, 81);
    let allowed = sys::socket_connect(socket, address, 80);
    let ok = denied == -(centaur_abi::Error::Ecapdenied as i64)
        && denied != -(centaur_abi::Error::Einval as i64)
        && allowed != -(centaur_abi::Error::Ecapdenied as i64);
    let _ = sys::cap_drop(socket);
    println!("QTEST: r5 net denied={denied} allowed={allowed} ok={ok}");
    ok
}

#[no_mangle]
extern "C" fn user_main() {
    let mode = args::arg(1).unwrap_or("caps");
    let ok = match mode {
        "revoke" => revoke(),
        "spawn" => spawn(),
        "net" => net(),
        _ => caps(),
    };
    exit(if ok { 0 } else { 1 });
}
