# ADR-0013: Driver registry, synchronous block devices, and input capabilities

- Status: accepted
- Date: 2026-11-27
- Phase: 6

## Context

Phase 6 adds three kinds of driver: a PS/2 keyboard, virtio-blk, and NVMe. They
have different transports, different completion models, and different consumers
(an input capability and a block interface). A monolithic "device manager"
would be premature, but an ad-hoc set of `if vendor == ...` checks would make
the next driver copy boilerplate and hide matching bugs.

## Decision

### Bus-level registry

`centaur_pci::DriverRegistry` stores drivers in registration order. A driver
declares a `DeviceMatch` over vendor, device, class, sub-class, and programming
interface, plus an `attach` callback. The bus offers every enumerated function
to the first matching driver.

The matching logic and precedence are host-tested with mock drivers. The kernel
supplies immutable `&'static dyn Driver` objects; no allocation or locking is
needed during the probe itself.

### Synchronous block trait

`centaur_block::BlockDevice` exposes blocking `read_blocks`, `write_blocks`, and
`flush`. Interrupt-driven completion is an implementation detail: the driver
waits on a kernel wait queue that its MSI-X handler wakes. Phase 7 therefore
does not care whether storage is virtio or NVMe.

The trait is object-safe and `Send + Sync`. Implementations serialise their own
hardware, typically with the kernel's sleeping `Mutex`; the device state is not
shared with the interrupt handler, which only sets a flag, acknowledges the
device, and wakes waiters.

### Input as a capability

The keyboard queue is an `InputDevice` kernel object. PID 1 receives an
`Input` handle with `READ | WAIT` rights and reads events through the
`input_read` syscall. There is no ambient keyboard access and no raw controller
port exposed to userland.

The queue is fixed-capacity (64 events). On overflow it drops the oldest event
and increments a counter, because an interrupt handler must never allocate or
block. Lock keys are tracked in the kernel; userland receives press/release
transitions and can apply its own policy.

### Polling fallbacks are explicit

If a device has no MSI/MSI-X capability, the block drivers poll their completion
queues with a deadline. The alternative — silently depending on an INTx pin
that firmware may not have routed — would produce a boot that hangs instead of a
driver that reports `Timeout`. The input timer tick also drains the 8042 output
buffer as a safety net for firmware that leaves IRQ1 unrouted; the normal path
is still the interrupt handler.

## Consequences

- Adding a driver means: a host-tested decoding crate, a `Driver`
  implementation, one `register_driver` call, and a qtest case.
- A driver that returns `false` from `attach` does not prevent another driver
  from being tried on a *different* device, but the registry does not retry the
  same device with a later rule. Registration order is priority, and the tests
  pin this behaviour.
- The block API can block, so it must not be called from an interrupt handler.
- The input capability is granted only to PID 1 in Phase 6; a future shell will
  need a way to pass it to children (`proc_spawn` already supports capability
  transfer).

## Alternatives considered

- **A single `DeviceManager` owning all drivers and devices.** More type-safe in
  some ways, but it would put transport-specific state behind one global lock
  and make the boot path harder to test.
- **Asynchronous block I/O with a completion queue.** Correct long-term, but
  Phase 7 needs a file system, not an I/O scheduler; a blocking wrapper is the
  smaller first step and can be implemented on top later.
- **Expose the raw 8042 ports to userland.** Ambient authority, and one bad
  command byte can disable the keyboard for the whole machine.
