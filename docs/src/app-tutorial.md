# Tutorial: write your first CentaurOS app

This walkthrough builds a small userland program, gives it a capability
manifest, starts it from `/etc/services`, and runs it under QEMU.

## 1. Create the crate

A userland program is a `no_std` binary that links `centaurlib`:

```toml
[package]
name = "hello"
version = "1.0.0"
edition = "2021"

[[bin]]
name = "hello"
path = "src/main.rs"

[dependencies]
centaurlib = { path = "../centaurlib" }
```

```rust
//! A minimal CentaurOS application.

#![no_std]
#![no_main]

use centaurlib::{fs, println};

#[no_mangle]
extern "C" fn user_main() {
    let name = centaurlib::args::arg(1).unwrap_or("world");
    println!("hello, {name}");

    // Everything is relative to the root capability in CENTAUR_ROOT.
    match fs::open("etc/hello.txt") {
        Ok(file) => match file.read_to_end(4096) {
            Ok(bytes) => {
                let text = core::str::from_utf8(&bytes).unwrap_or("<binary>");
                println!("{text}");
            }
            Err(error) => println!("read failed: {error}"),
        },
        Err(error) => println!("open failed: {error}"),
    }
}
```

`centaurlib` provides `_start`, the panic handler, the size-class heap, the
argument/environment reader, and the syscall wrappers. Do not define `main`.

## 2. Describe what it needs

Create `etc/manifests/hello.toml` in the image:

```toml
name = "hello"
version = "1.0.0"
role = "user"
optional = false
fs_read = ["/etc"]
fs_write = []
net = false
spawn = false
trace = false
args = ["CentaurOS"]
```

`fs_read` is a list of path prefixes. The launcher intersects it with
`/etc/policy.toml`; see the [manifest reference](manifests.md).

## 3. Start it

Add one line to `/etc/services`:

```text
hello /bin/hello
```

Init passes `args` from the manifest? No — service arguments come from the
services line. The manifest controls capabilities. The line above starts
`/bin/hello` with no arguments; to pass one, write `hello /bin/hello CentaurOS`.

Init gives every service two handles:

| Handle | Environment | Meaning |
| --- | --- | --- |
| 0 | `CENTAUR_LOG=0` | Log-channel endpoint (write formatted output here). |
| 1 | `CENTAUR_ROOT=1` | Root directory capability. |

`centaurlib` reads `CENTAUR_LOG` at startup, so `println!` goes to the log
service with no extra work. `fs::root_handle()` reads `CENTAUR_ROOT`.

## 4. Build and run

Add the binary to the image (the `centaur-utils` crate and `xtask` are good
examples), then:

```sh
cargo xtask iso
cargo xtask run
```

The program's output appears after the log service starts. During development,
`cargo xtask qtest --case normal` is faster: it boots headless, runs the
self-tests, and checks serial markers.

## 5. Use the async runtime

For I/O that should overlap, build a `Runtime` and await operations:

```rust
use centaurlib::{println, rt};

#[no_mangle]
extern "C" fn user_main() {
    let runtime = match rt::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            println!("no ring: {error}");
            return;
        }
    };
    runtime.block_on(async {
        let file = centaurlib::fs::open("etc/hello.txt").unwrap();
        let handle = file.handle();
        let mut buffer = [0u8; 64];
        if let Ok(count) = runtime.read(handle, 0, &mut buffer).await {
            let text = core::str::from_utf8(&buffer[..count]).unwrap_or("");
            println!("async read: {text}");
        }
        let _ = runtime.sleep(10_000_000).await; // 10 ms
    });
}
```

`rt::spawn_thread(|runtime| async move { ... })` runs a task on its own kernel
thread and ring, so timeouts and blocking receives genuinely overlap. The
single-threaded executor multiplexes cooperative tasks.

I/O futures never block the calling task: the ring admits the operation and the
executor waits on its completion queue, so one thread can keep many operations
in flight. Timers live in the executor rather than in the ring, so `sleep` costs
one `nanosleep` for the whole wait instead of a system call per timer. Dropping a
future before it completes asks the ring to cancel the operation, so an abandoned
read does not keep a buffer pinned. Host tests in `centaur-async` show the
scheduling, the timer ordering, and the cancel-on-drop path against a mock ring.

## 6. Ask for more only if you need it

If the app needs to create files, request `fs_write = ["/tmp"]` *and* ask the
policy owner to allow it:

```toml
[role.user]
read = ["/etc", "/bin"]
write = ["/tmp"]
```

A request outside those prefixes is denied. If `optional = true`, the app still
starts with the intersection; otherwise init refuses it and logs the denial.
