# ADR 0043: Polled xHCI with boot-protocol HID and one hub level

- Status: accepted (MG R8.4 implements it)
- Date: 2026-12-01
- Builds on: ADR-0012 (PCIe ECAM and MSI), ADR-0040 (guarded MMIO mappings),
  the `centaur-input` event pipeline

## Context

R8.4 needs a USB keyboard and mouse on QEMU's `qemu-xhci` and on real xHCI
controllers, feeding the existing input capability. xHCI adds a device context
array, command and event rings, several context layouts, and control transfers
before a single HID report can be read. The timer tick already exists at 1 kHz
and the input subsystem is edge-driven.

Two details caused most of the bring-up work:

1. **Transfer events report the residual length, not the transferred length.**
   An 8-byte interrupt request that returned a full report produces an event
   with length 0. Treating that as "no data" silently drops every key.
2. **The EP0 data stage must own `IOC` for control reads.** With `IOC` only on
   the status stage, the completion event carries the status TRB's zero length,
   so descriptor reads look empty.

## Decision

1. **Poll the event ring.** The controller is run with `INTE` clear; the event
   ring is drained from the timer tick and from the synchronous command/
   control wait loops. No MSI/MSI-X is enabled and no spin lock is taken from
   an interrupt handler. Latency is one tick (1 ms), which is below the HID
   report interval used by the test devices.
2. **One controller, root ports, one hub level.** Each root port is reset and
   enumerated; hubs are configured, their ports are powered and reset, and
   downstream devices get a route string plus parent hub/port fields. Nested
   hubs are logged and skipped.
3. **Boot protocol only.** HID interfaces with subclass 1 and protocol 1/2 are
   switched to boot protocol, so report decoding is the fixed 8-byte keyboard
   or 3-byte mouse format in `centaur-usb`. Report-protocol parsing is future
   work.
4. **Shared input queue.** USB reports become `centaur_input::Event`s and go
   through `input::inject_event`, so modifier state, repeat, and the userland
   queue are identical to PS/2. The qtest disables the 8042 to prove the source.
5. **Bounded synchronous waits.** Command and control waits are iteration
   bounded; a broken controller fails the probe instead of hanging boot.

## Consequences

- No interrupt latency work: a HID report is seen on the next timer tick.
- The driver does not take a sleeping lock in interrupt context, because it
  does not run in interrupt context at all.
- A hub adds a slot that is kept alive only for its contexts; its status-change
  endpoint is not configured. Downstream devices are found by a one-shot scan,
  not by hot-plug notifications.
- Report-protocol devices, isochronous endpoints, streams, and nested hubs are
  unsupported.
- The DCBAA is indexed by slot id and slot 0 stays unused, matching the xHCI
  specification and QEMU's implementation.
