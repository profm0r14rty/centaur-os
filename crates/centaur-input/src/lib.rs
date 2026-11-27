//! PS/2 input decoding for the Chiron kernel.
//!
//! The 8042 controller and the keyboard's set-2 scancode stream are the only
//! hardware-facing parts; everything here is pure logic so it can be tested on
//! the host with recorded byte sequences. The crate decodes make/break codes,
//! `E0`/`E1` prefixes, tracks modifiers and lock keys, maps a US layout, and
//! produces repeat events from a tick counter.
//!
//! See `docs/src/drivers.md` for the controller initialisation sequence and
//! `docs/adr/0013-driver-model.md` for the capability boundary.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(test)]
extern crate std;

pub mod keyboard;
pub mod mouse;
pub mod queue;

pub use keyboard::{
    character, KeyCode, KeyEvent, KeyState, Modifiers, RepeatState, ScancodeDecoder,
};
pub use mouse::{MouseEvent, MousePacketDecoder};
pub use queue::EventQueue;

/// One decoded input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A keyboard key transition (or repeat).
    Key(KeyEvent),
    /// A relative mouse movement with button state.
    Mouse(MouseEvent),
}
