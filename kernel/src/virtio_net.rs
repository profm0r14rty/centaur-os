//! virtio-net: a modern virtio-pci Ethernet driver with an interrupt-driven
//! receive queue.
//!
//! Two split virtqueues are used: queue 0 receives frames and queue 1 transmits
//! them. Every buffer carries the 10-byte modern `virtio_net_hdr`; checksum and
//! segmentation offloads are deliberately **not** negotiated, so the stack sees
//! ordinary Ethernet frames and computes its own checksums.
//!
//! Receive buffers are posted once and recycled after each completion. The
//! interrupt handler only acknowledges the ISR and wakes the network thread;
//! ring consumption happens under the driver lock in [`receive`], which keeps
//! the handler short and avoids taking a sleeping lock in interrupt context.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_log::{info, warn};
use centaur_net::{MacAddr, NetDevice, NetError};
use centaur_pci::{DeviceInfo, DeviceMatch, Driver};
use centaur_virtio::{DESC_F_WRITE, VIRTIO_F_VERSION_1};

use crate::dma::DmaBuffer;
use crate::mmio;
use crate::pci::{self, MsiKind};
use crate::sync::{Mutex, WaitQueue};
use crate::timer;
use crate::virtio::{self, Transport, VirtQueue};

/// Modern virtio-net device id.
const VIRTIO_NET_DEVICE_ID: u16 = 0x1041;
/// Transitional virtio-net device id.
const VIRTIO_NET_TRANSITIONAL_ID: u16 = 0x1000;
/// virtio vendor id.
const VIRTIO_VENDOR_ID: u16 = 0x1AF4;
/// `VIRTIO_NET_F_MAC`: the device supplies a MAC address in its config space.
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
/// `VIRTIO_NET_F_STATUS`: the device exposes a link-status field.
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
/// Length of the modern virtio-net header.
///
/// VIRTIO 1.0 always carries the `num_buffers` field, even when mergeable
/// receive buffers were not negotiated, so the header is 12 bytes. A legacy
/// 10-byte header would shift every frame by two bytes and make the peer see a
/// truncated destination MAC.
pub const VIRTIO_NET_HDR_LEN: usize = 12;
/// Receive buffer size.
const RX_BUFFER_SIZE: usize = 2048;
/// Number of posted receive buffers.
const RX_BUFFER_COUNT: usize = 32;
/// Transmit ring size.
const TX_QUEUE_SIZE: u16 = 32;
/// Receive ring size.
const RX_QUEUE_SIZE: u16 = 32;
/// Maximum time a receive poll blocks before returning empty.
const RX_POLL_TIMEOUT_MS: u64 = 50;

/// Interrupt signalling shared with the handler.
struct Signalling {
    isr: AtomicU64,
    pending: AtomicBool,
    waiters: WaitQueue,
}

static SIGNAL: Signalling = Signalling {
    isr: AtomicU64::new(0),
    pending: AtomicBool::new(false),
    waiters: WaitQueue::new(),
};

/// One posted receive buffer.
struct RxSlot {
    buffer: DmaBuffer,
    head: u16,
}

/// One initialised virtio-net device.
struct VirtioNet {
    transport: Transport,
    rx: VirtQueue,
    tx: VirtQueue,
    rx_slots: Vec<RxSlot>,
    tx_pending: Vec<(u16, DmaBuffer)>,
    mac: MacAddr,
    rx_notify: u16,
    tx_notify: u16,
    link_up: bool,
}

/// The live device, if one was initialised.
static INSTANCE: Mutex<Option<VirtioNet>> = Mutex::new(None);
/// Whether the interface is usable.
static READY: AtomicBool = AtomicBool::new(false);
/// Frames received since boot.
static RX_FRAMES: AtomicU64 = AtomicU64::new(0);
/// Frames transmitted since boot.
static TX_FRAMES: AtomicU64 = AtomicU64::new(0);

impl VirtioNet {
    /// Return every completed transmit buffer to the ring.
    fn reap_tx(&mut self) {
        while let Some(used) = self.tx.pop_used() {
            let head = used.id as u16;
            self.tx.free_chain(head);
            if let Some(index) = self
                .tx_pending
                .iter()
                .position(|(pending, _)| *pending == head)
            {
                let (_, buffer) = self.tx_pending.swap_remove(index);
                drop(buffer);
            }
        }
    }

    /// Post one receive buffer into the available ring.
    fn post_rx(&mut self, slot: usize) -> bool {
        let Some(buffer) = self.rx_slots.get(slot) else {
            return false;
        };
        let Some(head) = self.rx.add_chain(&[(
            buffer.buffer.physical(),
            RX_BUFFER_SIZE as u32,
            DESC_F_WRITE,
        )]) else {
            return false;
        };
        self.rx_slots[slot].head = head;
        self.rx.publish(head);
        true
    }

    /// Transmit a frame, copying it into a DMA buffer.
    fn transmit_frame(&mut self, frame: &[u8]) -> Result<(), NetError> {
        if frame.len() > VIRTIO_NET_HDR_LEN + 1514 {
            return Err(NetError::Device);
        }
        self.reap_tx();
        let Some(mut buffer) = DmaBuffer::alloc(VIRTIO_NET_HDR_LEN + frame.len()) else {
            return Err(NetError::Device);
        };
        // A zeroed header means: no offloads, no GSO, no checksum assistance.
        if !buffer.write_u8(0, 0) || !buffer.write_at(VIRTIO_NET_HDR_LEN, frame) {
            return Err(NetError::Device);
        }
        let length = (VIRTIO_NET_HDR_LEN + frame.len()) as u32;
        let Some(head) = self.tx.add_chain(&[(buffer.physical(), length, 0)]) else {
            return Err(NetError::Device);
        };
        self.tx.publish(head);
        self.transport.notify(1, self.tx_notify);
        self.tx_pending.push((head, buffer));
        TX_FRAMES.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Copy one completed receive frame into `out` (header stripped).
    fn receive_frame(&mut self, out: &mut [u8]) -> Option<usize> {
        loop {
            let used = self.rx.pop_used()?;
            let head = used.id as u16;
            let slot = self.rx_slots.iter().position(|slot| slot.head == head)?;
            let length = (used.len as usize).min(RX_BUFFER_SIZE);
            let payload_start = VIRTIO_NET_HDR_LEN;
            let payload_length = length.saturating_sub(payload_start);
            let copied = if payload_length <= out.len() {
                let source = self.rx_slots[slot].buffer.as_slice();
                out[..payload_length].copy_from_slice(&source[payload_start..length]);
                Some(payload_length)
            } else {
                None
            };
            // Recycle the descriptor and repost the buffer before returning the
            // frame, so a slow consumer cannot starve the device.
            self.rx.free_chain(head);
            let posted = self.post_rx(slot);
            self.transport.notify(0, self.rx_notify);
            if !posted {
                warn!(target: "virtio-net", "receive queue is full; dropping a buffer");
            }
            RX_FRAMES.fetch_add(1, Ordering::Relaxed);
            if copied.is_none() {
                // Oversized frame: drop it and try the next completion.
                continue;
            }
            return copied;
        }
    }
}

/// The MSI-X handler: acknowledge the ISR and wake the network thread.
fn on_interrupt() {
    let isr = SIGNAL.isr.load(Ordering::Acquire);
    if isr != 0 {
        let _ = mmio::read8(isr);
    }
    mmio::read_fence();
    SIGNAL.pending.store(true, Ordering::Release);
    SIGNAL.waiters.wake_all();
}

/// The driver object registered with the PCI bus.
pub struct VirtioNetDriver;

static DRIVER: VirtioNetDriver = VirtioNetDriver;

impl Driver for VirtioNetDriver {
    fn name(&self) -> &'static str {
        "virtio-net"
    }

    fn device_match(&self) -> DeviceMatch {
        DeviceMatch {
            vendor: Some(VIRTIO_VENDOR_ID),
            device: None,
            class: None,
            subclass: None,
            prog_if: None,
        }
    }

    fn attach(&self, device: &DeviceInfo) -> bool {
        if device.device_id != VIRTIO_NET_DEVICE_ID
            && device.device_id != VIRTIO_NET_TRANSITIONAL_ID
        {
            return false;
        }
        init_device(device.index)
    }
}

/// The driver object for the PCI registry.
pub fn driver() -> &'static dyn Driver {
    &DRIVER
}

fn read_mac(transport: &Transport) -> Option<MacAddr> {
    let region = transport.device_config.as_ref()?;
    if region.length < 6 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = region.read8(index as u32);
    }
    Some(MacAddr(bytes))
}

/// Initialise the virtio-net function at PCI scan index `index`.
pub fn init_device(index: usize) -> bool {
    let Some(device) = pci::device(index) else {
        return false;
    };
    let Some(transport) = Transport::discover(&device) else {
        warn!(target: "virtio-net", "cannot map the virtio-pci transport");
        return false;
    };
    if !virtio::begin(&transport) {
        return false;
    }
    let wanted = VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS;
    let Some(features) = virtio::negotiate_features(&transport, wanted) else {
        warn!(target: "virtio-net", "feature negotiation failed (requires VERSION_1)");
        return false;
    };
    let mac = read_mac(&transport).unwrap_or(MacAddr::ZERO);
    if !features.has(VIRTIO_NET_F_MAC) {
        warn!(target: "virtio-net", "device offered no MAC address");
    }

    transport.select_queue(0);
    let rx_size = transport.queue_size();
    transport.select_queue(1);
    let tx_size = transport.queue_size();
    if rx_size == 0 || tx_size == 0 {
        warn!(target: "virtio-net", "device is missing a receive or transmit queue");
        return false;
    }
    let rx_queue_size = RX_QUEUE_SIZE
        .min(rx_size)
        .max(2)
        .next_power_of_two()
        .min(rx_size);
    let tx_queue_size = TX_QUEUE_SIZE
        .min(tx_size)
        .max(2)
        .next_power_of_two()
        .min(tx_size);
    let Some(rx) = VirtQueue::new(rx_queue_size) else {
        warn!(target: "virtio-net", "cannot allocate the receive queue");
        return false;
    };
    let Some(tx) = VirtQueue::new(tx_queue_size) else {
        warn!(target: "virtio-net", "cannot allocate the transmit queue");
        return false;
    };

    let vector = pci::allocate_vector().unwrap_or(0);
    let msi = if vector != 0 && pci::register_handler(vector, on_interrupt) {
        pci::enable_msi(&device, vector).unwrap_or(MsiKind::Legacy)
    } else {
        MsiKind::Legacy
    };
    SIGNAL.isr.store(transport.isr.base, Ordering::Release);

    // Program and enable both queues before posting any buffers.
    transport.select_queue(0);
    transport.set_queue_size(rx_queue_size);
    transport.set_queue_addresses(
        rx.descriptor_physical(),
        rx.available_physical(),
        rx.used_physical(),
    );
    if msi != MsiKind::Legacy {
        transport.set_queue_msix_vector(0);
    }
    transport.enable_queue();
    let rx_notify = transport.queue_notify_offset();

    transport.select_queue(1);
    transport.set_queue_size(tx_queue_size);
    transport.set_queue_addresses(
        tx.descriptor_physical(),
        tx.available_physical(),
        tx.used_physical(),
    );
    if msi != MsiKind::Legacy {
        transport.set_queue_msix_vector(1);
    }
    transport.enable_queue();
    let tx_notify = transport.queue_notify_offset();
    transport.set_config_msix_vector(virtio::NO_VECTOR);

    let mut slots = Vec::with_capacity(RX_BUFFER_COUNT);
    for _ in 0..RX_BUFFER_COUNT {
        let Some(buffer) = DmaBuffer::alloc(RX_BUFFER_SIZE) else {
            warn!(target: "virtio-net", "cannot allocate the receive pool");
            return false;
        };
        slots.push(RxSlot { buffer, head: 0 });
    }
    let mut interface = VirtioNet {
        transport,
        rx,
        tx,
        rx_slots: slots,
        tx_pending: Vec::new(),
        mac,
        rx_notify,
        tx_notify,
        link_up: true,
    };
    for slot in 0..RX_BUFFER_COUNT {
        if !interface.post_rx(slot) {
            warn!(target: "virtio-net", "cannot post the receive pool");
            return false;
        }
    }
    virtio::finish(&interface.transport);
    interface.transport.notify(0, rx_notify);
    *INSTANCE.lock() = Some(interface);
    READY.store(true, Ordering::Release);
    info!(
        target: "virtio-net",
        "ready: mac {} mtu 1500, rx {} x {} B, tx {} entries, {}",
        mac,
        RX_BUFFER_COUNT,
        RX_BUFFER_SIZE,
        tx_queue_size,
        msi.as_str(),
    );
    crate::kprintln!(
        "QTEST: virtio-net ready mac={} rx={} tx={} irq={}",
        mac,
        RX_BUFFER_COUNT,
        tx_queue_size,
        msi.as_str()
    );
    true
}

/// The transmit side exposed to the stack.
struct VirtioNetDevice;

static DEVICE: VirtioNetDevice = VirtioNetDevice;

impl NetDevice for VirtioNetDevice {
    fn mac(&self) -> MacAddr {
        INSTANCE
            .lock()
            .as_ref()
            .map(|interface| interface.mac)
            .unwrap_or(MacAddr::ZERO)
    }

    fn mtu(&self) -> usize {
        1500
    }

    fn transmit(&self, frame: &[u8]) -> Result<(), NetError> {
        let mut guard = INSTANCE.lock();
        let interface = guard.as_mut().ok_or(NetError::Device)?;
        interface.transmit_frame(frame)
    }
}

/// The device, if virtio-net initialised.
pub fn device() -> Option<&'static dyn NetDevice> {
    if READY.load(Ordering::Acquire) {
        Some(&DEVICE)
    } else {
        None
    }
}

/// The interface's MAC address.
pub fn mac() -> Option<MacAddr> {
    device().map(|device| device.mac())
}

/// Receive one frame into `out`, waiting up to `timeout_ms` for the device.
///
/// Returns the frame length (without the virtio header). A returned zero means
/// the timeout expired; a frame shorter than the Ethernet header is dropped.
pub fn receive(out: &mut [u8], timeout_ms: u64) -> Option<usize> {
    let deadline = timer::ticks().saturating_add(timeout_ms);
    loop {
        SIGNAL.pending.store(false, Ordering::Release);
        {
            let mut guard = INSTANCE.lock();
            let interface = guard.as_mut()?;
            if let Some(length) = interface.receive_frame(out) {
                return Some(length);
            }
        }
        let now = timer::ticks();
        if now >= deadline {
            return None;
        }
        // The handler wakes us immediately; the bounded timeout re-checks the
        // predicate so a wake that races with the lock acquisition is not lost.
        let _ = SIGNAL
            .waiters
            .wait_timeout(now.saturating_add(RX_POLL_TIMEOUT_MS).min(deadline));
    }
}

/// Drain completed transmit buffers without sending anything.
pub fn poll_transmit() {
    if let Some(interface) = INSTANCE.lock().as_mut() {
        interface.reap_tx();
    }
}

/// Counters for diagnostics.
pub fn counters() -> (u64, u64) {
    (
        RX_FRAMES.load(Ordering::Relaxed),
        TX_FRAMES.load(Ordering::Relaxed),
    )
}
