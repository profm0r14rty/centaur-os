//! MG R6.1 pipe and structured-stream self-test.
//!
//! The parent role creates pipes, spawns the same binary in a child role, and
//! checks structured values, raw text, stdin/EOF, `EPIPE`, backpressure, and a
//! separate stderr stream. Init runs it when `/etc/r6pipe` is present.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;

use centaur_shell_core::value::{Table, Value};
use centaurlib::pipe::{self, PipePair};
use centaurlib::proc::{self, Child, Stdio};
use centaurlib::stream::{StreamReader, StreamWriter};
use centaurlib::{args, io, sys};

use centaur_utils::util;

/// Largest payload the backpressure case sends.
const BIG: usize = 128 * 1024;

#[no_mangle]
extern "C" fn user_main() {
    let argv = util::args();
    match argv.get(1).map(String::as_str).unwrap_or("parent") {
        "child-structured" => child_structured(),
        "child-raw" => child_raw(),
        "child-stdin" => child_stdin(),
        "child-drain" => child_drain(),
        "child-stderr" => child_stderr(),
        _ => parent(),
    }
}

/// Fail the whole test with a marker and a non-zero exit.
fn fail(message: &str) -> ! {
    util::out("QTEST: r6 pipe FAILED ");
    util::out(message);
    util::out("\n");
    centaurlib::exit(1)
}

/// A checked result.
fn ok<T>(result: centaurlib::Result<T>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => fail(&alloc::format!("{what}: {error}")),
    }
}

/// Assert a condition.
fn expect(condition: bool, what: &str) {
    if !condition {
        fail(what);
    }
}

fn new_pipe() -> PipePair {
    ok(pipe::create(), "create pipe")
}

fn spawn_child(mode: &str, stdio: Stdio) -> Child {
    let root = util::root();
    let spawn_cap = args::env_u64("CENTAUR_SPAWN").unwrap_or(0);
    let argv = ["r6pipe", mode];
    match proc::spawn_with_stdio(
        root,
        "bin/r6pipe",
        &argv,
        &[],
        &[],
        spawn_cap,
        "bin/r6pipe",
        stdio,
    ) {
        Ok(child) => child,
        Err(error) => fail(&alloc::format!("spawn {mode}: {error}")),
    }
}

fn drop_handle(handle: u64) {
    let _ = sys::cap_drop(handle);
}

fn parent() {
    structured_stdout();
    raw_stdout();
    stdin_eof();
    write_after_reader_close();
    backpressure();
    separate_stderr();
    util::out("QTEST: r6 pipe ok\n");
    centaurlib::exit(0)
}

fn structured_stdout() {
    let pipe = new_pipe();
    let child = spawn_child(
        "child-structured",
        Stdio {
            stdout: Some(pipe.write),
            ..Stdio::default()
        },
    );
    drop_handle(pipe.write);
    let mut reader = StreamReader::new(pipe.read);
    let values = ok(reader.values(16), "read structured values");
    drop_handle(pipe.read);
    let status = ok(child.wait(), "wait structured child");
    expect(status == 0, "structured child status");
    expect(values.len() == 3, "structured value count");
    expect(values[0] == Value::Int(7), "structured int");
    expect(
        values[1] == Value::Str(String::from("hello")),
        "structured string",
    );
    let table = Table::new(
        vec![String::from("name"), String::from("size")],
        vec![vec![Value::Str(String::from("a")), Value::Size(1024)]],
    );
    expect(values[2] == Value::Table(table), "structured table");
}

fn raw_stdout() {
    let pipe = new_pipe();
    let child = spawn_child(
        "child-raw",
        Stdio {
            stdout: Some(pipe.write),
            ..Stdio::default()
        },
    );
    drop_handle(pipe.write);
    let mut reader = StreamReader::new(pipe.read);
    let bytes = ok(reader.read_to_end(1024), "read raw bytes");
    drop_handle(pipe.read);
    let status = ok(child.wait(), "wait raw child");
    expect(status == 0, "raw child status");
    expect(bytes == b"hello raw\n", "raw payload");
}

fn stdin_eof() {
    let pipe = new_pipe();
    let child = spawn_child(
        "child-stdin",
        Stdio {
            stdin: Some(pipe.read),
            ..Stdio::default()
        },
    );
    drop_handle(pipe.read);
    let mut writer = StreamWriter::new(pipe.write);
    ok(writer.write(b"abcde"), "write child stdin");
    drop_handle(pipe.write);
    let status = ok(child.wait(), "wait stdin child");
    expect(status == 5, "stdin byte count");
}

fn write_after_reader_close() {
    let pipe = new_pipe();
    drop_handle(pipe.read);
    let mut writer = StreamWriter::new(pipe.write);
    let result = writer.write(b"x");
    expect(
        matches!(result, Err(centaurlib::Error::EPIPE)),
        "write after reader close is EPIPE",
    );
    drop_handle(pipe.write);
}

fn backpressure() {
    let pipe = new_pipe();
    let child = spawn_child(
        "child-drain",
        Stdio {
            stdin: Some(pipe.read),
            ..Stdio::default()
        },
    );
    drop_handle(pipe.read);
    let payload = vec![b'x'; BIG];
    let mut writer = StreamWriter::new(pipe.write);
    ok(writer.write(&payload), "write 128 KiB");
    drop_handle(pipe.write);
    let status = ok(child.wait(), "wait drain child");
    expect(status as usize == BIG, "drained byte count");
}

fn separate_stderr() {
    let out = new_pipe();
    let err = new_pipe();
    let child = spawn_child(
        "child-stderr",
        Stdio {
            stdout: Some(out.write),
            stderr: Some(err.write),
            ..Stdio::default()
        },
    );
    drop_handle(out.write);
    drop_handle(err.write);
    let mut out_reader = StreamReader::new(out.read);
    let values = ok(out_reader.values(4), "read stderr-case stdout");
    drop_handle(out.read);
    let status = ok(child.wait(), "wait stderr child");
    let mut err_reader = StreamReader::new(err.read);
    let bytes = ok(err_reader.read_to_end(1024), "read stderr");
    drop_handle(err.read);
    expect(status == 0, "stderr child status");
    expect(
        values == vec![Value::Str(String::from("out"))],
        "stdout value",
    );
    expect(bytes == b"err", "stderr payload");
}

fn child_structured() -> ! {
    let mut out = io::stdout();
    ok(out.emit(&Value::Int(7)), "emit int");
    ok(out.emit(&Value::Str(String::from("hello"))), "emit string");
    let table = Table::new(
        vec![String::from("name"), String::from("size")],
        vec![vec![Value::Str(String::from("a")), Value::Size(1024)]],
    );
    ok(out.emit(&Value::Table(table)), "emit table");
    centaurlib::exit(0)
}

fn child_raw() -> ! {
    ok(io::stdout().write(b"hello raw\n"), "write raw");
    centaurlib::exit(0)
}

fn child_stdin() -> ! {
    let data = ok(io::stdin().read_to_end(1024), "read stdin");
    centaurlib::exit(data.len() as i32)
}

fn child_drain() -> ! {
    let data = ok(io::stdin().read_to_end(BIG + 4096), "drain stdin");
    centaurlib::exit(data.len() as i32)
}

fn child_stderr() -> ! {
    ok(
        io::stdout().emit(&Value::Str(String::from("out"))),
        "emit out",
    );
    io::stderr().write(b"err");
    centaurlib::exit(0)
}
