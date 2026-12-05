//! PS/2 controller bring-up and the keyboard input capability.
//!
//! The 8042 is programmed directly: both ports are disabled, the output buffer
//! is flushed, the controller self-test must return `0x55`, translation is
//! turned off so the keyboard's native set-2 scancodes arrive unchanged, and
//! the keyboard is put into scancode set 2 and enabled. IRQ1 is routed through
//! the I/O APIC to vector [`IRQ_VECTOR`].
//!
//! Decoded events go into a fixed-size [`EventQueue`] inside an
//! [`InputDevice`]. A handle to that device is a normal kernel object
//! ([`KernelObject::Input`]), so userland reads events through the
//! `input_read` syscall rather than touching the controller.
//!
//! The optional PS/2 mouse is deliberately left disabled; the packet decoder
//! is implemented and unit-tested in `centaur-input`, but enabling AUX together
//! with the keyboard needs an auxiliary IRQ stream that Phase 6 does not use.

use alloc::sync::Arc;
#[cfg(any(
    feature = "qtest-input",
    feature = "qtest-usb-input",
    feature = "qtest-usb-hub"
))]
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_input::{Event, EventQueue, Modifiers, RepeatState, ScancodeDecoder};
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};

#[cfg(feature = "selftest")]
use crate::kobject::KernelObject;
use crate::sync::LazyLock;
use crate::{apic, cpu, timer};

/// Interrupt vector used by the keyboard.
pub const IRQ_VECTOR: u8 = 0x21;
/// ISA IRQ of the keyboard controller.
const KEYBOARD_IRQ: u8 = 1;
/// 8042 status port.
const STATUS_PORT: u16 = 0x64;
/// 8042 command port.
const COMMAND_PORT: u16 = 0x64;
/// 8042 data port.
const DATA_PORT: u16 = 0x60;
/// Output buffer full.
const STATUS_OUTPUT_FULL: u8 = 0x01;
/// Input buffer full.
const STATUS_INPUT_FULL: u8 = 0x02;
/// Auxiliary (mouse) data.
const STATUS_AUX: u8 = 0x20;
/// Controller command: read configuration byte.
const CMD_READ_CONFIG: u8 = 0x20;
/// Controller command: write configuration byte.
const CMD_WRITE_CONFIG: u8 = 0x60;
/// Controller command: disable auxiliary device.
const CMD_DISABLE_AUX: u8 = 0xA7;
/// Controller command: disable keyboard.
const CMD_DISABLE_KEYBOARD: u8 = 0xAD;
/// Controller command: enable keyboard.
const CMD_ENABLE_KEYBOARD: u8 = 0xAE;
/// Controller command: self-test.
const CMD_SELF_TEST: u8 = 0xAA;
/// Controller self-test success value.
const SELF_TEST_OK: u8 = 0x55;
/// Keyboard command: set/get scancode set.
const KBD_SET_SCANCODE_SET: u8 = 0xF0;
/// Keyboard command: enable scanning.
const KBD_ENABLE_SCANNING: u8 = 0xF4;
/// Keyboard ACK.
const KBD_ACK: u8 = 0xFA;
/// Bounded controller poll count (a stuck bus must not hang boot).
const CONTROLLER_POLL_LIMIT: u32 = 100_000;
/// Keyboard events retained for userland.
const QUEUE_CAPACITY: usize = 64;

/// Keyboard and repeat state protected against the IRQ.
struct InputState {
    decoder: ScancodeDecoder,
    modifiers: Modifiers,
    repeat: RepeatState,
    queue: EventQueue<Event, QUEUE_CAPACITY>,
}

/// The input device exposed as a capability.
pub struct InputDevice {
    state: IrqSpinLock<InputState>,
}

impl InputDevice {
    const fn new() -> Self {
        Self {
            state: IrqSpinLock::new(InputState {
                decoder: ScancodeDecoder::new(),
                modifiers: Modifiers {
                    shift: false,
                    ctrl: false,
                    alt: false,
                    meta: false,
                    caps_lock: false,
                    num_lock: false,
                    scroll_lock: false,
                },
                repeat: RepeatState::new(500, 33),
                queue: EventQueue::new(),
            }),
        }
    }

    #[allow(dead_code)] // used by the qtest input waiter and future readers
    /// Remove the oldest queued event.
    pub fn pop(&self) -> Option<Event> {
        self.state.lock().queue.pop()
    }
}

/// Inject an event decoded outside the 8042 (USB HID).
///
/// The shared queue, modifier state, and repeat engine stay in one place, so
/// userland cannot tell which transport produced an event.
pub fn inject_event(event: Event) {
    if !crate::sched::is_ready() {
        return;
    }
    let mut state = DEVICE.force().state.lock();
    if let Event::Key(key) = event {
        let _ = state.modifiers.update(&key);
        state.repeat.key(&key, timer::ticks());
    }
    state.queue.push(event);
}

/// Number of keyboard interrupts serviced.
static IRQS: AtomicU64 = AtomicU64::new(0);

/// The singleton input device.
static DEVICE: LazyLock<Arc<InputDevice>, fn() -> Arc<InputDevice>> =
    LazyLock::new(|| Arc::new(InputDevice::new()));

/// The process-wide input device.
pub fn device() -> Arc<InputDevice> {
    DEVICE.force().clone()
}

/// Initialise the 8042 controller, the keyboard, and IRQ1.
///
/// Returns `false` when the controller or keyboard did not acknowledge the
/// configuration sequence. The input capability still exists, but produces no
/// events.
pub fn init() -> bool {
    let _ = DEVICE.force();
    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    let passed = configure_controller();
    cpu::write_flags(flags);

    if !passed {
        warn!(target: "input", "PS/2 controller or keyboard did not initialise");
        return false;
    }
    if !apic::route_isa_irq(KEYBOARD_IRQ, IRQ_VECTOR) {
        warn!(target: "input", "cannot route keyboard IRQ1 through the I/O APIC");
        return false;
    }
    info!(
        target: "input",
        "PS/2 keyboard ready: scancode set 2, translation off, IRQ1 -> vector {:#x}",
        IRQ_VECTOR
    );
    true
}

/// Program the controller and keyboard.
fn configure_controller() -> bool {
    // Disable both ports before touching the configuration byte.
    if !controller_command(CMD_DISABLE_KEYBOARD) || !controller_command(CMD_DISABLE_AUX) {
        return false;
    }
    flush_output();

    // Read-modify-write the configuration byte: keyboard interrupt on,
    // auxiliary interrupt off, translation off.
    if !controller_command(CMD_READ_CONFIG) {
        return false;
    }
    let Some(mut config) = read_data() else {
        return false;
    };
    config |= 1 << 0;
    config &= !(1 << 1);
    config &= !(1 << 4); // keyboard clock enabled
    config &= !(1 << 6);
    if !controller_command(CMD_WRITE_CONFIG) || !write_data(config) {
        return false;
    }

    if !controller_command(CMD_SELF_TEST) {
        return false;
    }
    if read_data() != Some(SELF_TEST_OK) {
        return false;
    }

    if !controller_command(CMD_ENABLE_KEYBOARD) {
        return false;
    }
    flush_output();

    // Select scancode set 2 and enable scanning. Each command is acknowledged
    // with 0xFA; a missing ACK means the keyboard is absent.
    if !keyboard_command(KBD_SET_SCANCODE_SET) || !keyboard_command(0x02) {
        return false;
    }
    if !keyboard_command(KBD_ENABLE_SCANNING) {
        return false;
    }
    flush_output();
    true
}

/// Wait until the controller accepts a command byte.
fn wait_input_clear() -> bool {
    for _ in 0..CONTROLLER_POLL_LIMIT {
        if cpu::inb(STATUS_PORT) & STATUS_INPUT_FULL == 0 {
            return true;
        }
        cpu::io_wait();
    }
    false
}

/// Wait until the controller has a byte to read.
fn wait_output_full() -> bool {
    for _ in 0..CONTROLLER_POLL_LIMIT {
        if cpu::inb(STATUS_PORT) & STATUS_OUTPUT_FULL != 0 {
            return true;
        }
        cpu::io_wait();
    }
    false
}

/// Send one controller command byte.
fn controller_command(command: u8) -> bool {
    if !wait_input_clear() {
        return false;
    }
    cpu::outb(COMMAND_PORT, command);
    true
}

/// Send one keyboard data byte.
fn write_data(data: u8) -> bool {
    if !wait_input_clear() {
        return false;
    }
    cpu::outb(DATA_PORT, data);
    true
}

/// Read one byte from the controller, ignoring a missing response.
fn read_data() -> Option<u8> {
    if !wait_output_full() {
        return None;
    }
    Some(cpu::inb(DATA_PORT))
}

/// Send a keyboard command and require an ACK.
fn keyboard_command(command: u8) -> bool {
    if !write_data(command) {
        return false;
    }
    read_data() == Some(KBD_ACK)
}

/// Discard every pending controller byte.
fn flush_output() {
    for _ in 0..64 {
        let status = cpu::inb(STATUS_PORT);
        if status & STATUS_OUTPUT_FULL == 0 {
            break;
        }
        let _ = cpu::inb(DATA_PORT);
    }
}

/// Drain the controller's output buffer into the decode pipeline.
///
/// A bounded loop: an interrupt storm or a stuck controller must not lock the
/// CPU in the handler. Auxiliary (mouse) bytes are discarded; the mouse is not
/// enabled in Phase 6.
fn drain(state: &mut InputState) {
    for _ in 0..64 {
        let status = cpu::inb(STATUS_PORT);
        if status & STATUS_OUTPUT_FULL == 0 {
            break;
        }
        let byte = cpu::inb(DATA_PORT);
        if status & STATUS_AUX != 0 {
            continue;
        }
        let Some(event) = state.decoder.push(byte) else {
            continue;
        };
        let _ = state.modifiers.update(&event);
        state.queue.push(Event::Key(event));
        state.repeat.key(&event, timer::ticks());
    }
}

/// Drain the controller from IRQ1.
pub fn on_irq() {
    // The scheduler installs the per-CPU record; `IrqSpinLock` and the queue
    // need it before the first keyboard interrupt can be handled.
    if !crate::sched::is_ready() {
        return;
    }
    IRQS.fetch_add(1, Ordering::Relaxed);
    let mut state = DEVICE.force().state.lock();
    drain(&mut state);
}

/// Number of keyboard interrupts handled since boot.
pub fn irq_count() -> u64 {
    IRQS.load(Ordering::Relaxed)
}

/// Drive typematic repeat and poll the controller from the timer tick.
///
/// The poll is a safety net for firmware that leaves IRQ1 unrouted; the normal
/// path is the interrupt handler above. When the interrupt is working the
/// output buffer is already empty here.
pub fn on_tick() {
    // Timer ticks start before `input::init` and before the scheduler exists.
    if !crate::sched::is_ready() {
        return;
    }
    // USB HID reports are drained from the xHCI event ring before taking the
    // input lock; `inject_event` takes it itself.
    crate::xhci::on_tick();
    let mut state = DEVICE.force().state.lock();
    drain(&mut state);
    if let Some(event) = state.repeat.poll(timer::ticks()) {
        state.queue.push(Event::Key(event));
    }
}

/// Drain up to `out.len()` events for a capability consumer.
pub fn read_events(device: &InputDevice, out: &mut [centaur_abi::InputEvent]) -> usize {
    let mut state = device.state.lock();
    let mut count = 0;
    while count < out.len() {
        let Some(event) = state.queue.pop() else {
            break;
        };
        out[count] = to_abi(event);
        count += 1;
    }
    count
}

/// Convert a decoded event to its ABI representation.
pub fn to_abi(event: Event) -> centaur_abi::InputEvent {
    match event {
        Event::Key(key) => centaur_abi::InputEvent {
            kind: centaur_abi::INPUT_EVENT_KEY,
            code: key.code as u32,
            x: 0,
            y: 0,
            flags: match key.state {
                centaur_input::KeyState::Pressed => centaur_abi::INPUT_FLAG_PRESSED,
                centaur_input::KeyState::Released => 0,
            } | if key.extended {
                centaur_abi::INPUT_FLAG_EXTENDED
            } else {
                0
            },
            _reserved: 0,
        },
        Event::Mouse(mouse) => centaur_abi::InputEvent {
            kind: centaur_abi::INPUT_EVENT_MOUSE,
            code: u32::from(mouse.buttons),
            x: i32::from(mouse.dx),
            y: i32::from(mouse.dy),
            flags: u32::from(mouse.x_overflow) | (u32::from(mouse.y_overflow) << 1),
            _reserved: 0,
        },
    }
}

/// Run a synthetic decode-through-capability self-test.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let device = device();
    let mut state = device.state.lock();
    // Feed "shift, a, release a, release shift" and verify the queued events
    // and the modifier state.
    let bytes = [0x12u8, 0x1C, 0xF0, 0x1C, 0xF0, 0x12];
    for byte in bytes {
        if let Some(event) = state.decoder.push(byte) {
            let _ = state.modifiers.update(&event);
            state.queue.push(Event::Key(event));
        }
    }
    let modifiers = state.modifiers;
    drop(state);

    let mut events = [centaur_abi::InputEvent::default(); 8];
    let count = read_events(&device, &mut events);
    let object = KernelObject::Input(device.clone());
    let passed = object.kind() == crate::kobject::KIND_INPUT
        && count == 4
        && events[0].code == centaur_input::KeyCode::LeftShift as u32
        && events[1].code == centaur_input::KeyCode::A as u32
        && events[1].flags & centaur_abi::INPUT_FLAG_PRESSED != 0
        && events[2].flags & centaur_abi::INPUT_FLAG_PRESSED == 0
        && !modifiers.shift;
    if passed {
        crate::kqtest!("QTEST: input decode ok events={count}");
    }
    passed
}

#[cfg(any(
    feature = "qtest-input",
    feature = "qtest-usb-input",
    feature = "qtest-usb-hub"
))]
/// Wait until every key in `codes` has been pressed, sleeping between polls.
///
/// Used by the qtest input case, which injects keys through the QEMU monitor.
/// Modifier and release events are drained but ignored. Returns `false` on the
/// deadline and logs what was actually seen.
pub fn wait_for_presses(codes: &[centaur_input::KeyCode], deadline_ms: u64) -> bool {
    let device = device();
    let deadline = timer::ticks().saturating_add(deadline_ms);
    let mut remaining: Vec<centaur_input::KeyCode> = codes.to_vec();
    let mut seen: Vec<centaur_input::KeyCode> = Vec::new();
    while timer::ticks() < deadline {
        while let Some(event) = device.pop() {
            if let Event::Key(key) = event {
                if key.is_press() {
                    seen.push(key.code);
                    if let Some(position) = remaining.iter().position(|code| *code == key.code) {
                        remaining.remove(position);
                        if remaining.is_empty() {
                            return true;
                        }
                    }
                }
            }
        }
        crate::sched::sleep_ms(5);
    }
    warn!(
        target: "input",
        "timed out waiting for {:?}; saw {:?}",
        remaining,
        seen
    );
    false
}
