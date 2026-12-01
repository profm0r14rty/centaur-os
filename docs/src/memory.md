# Memory

Memory management is split between a host-testable core (`centaur-mm`) and thin
kernel glue. The kernel owns the hardware tables and the frame allocator; the
core owns address validation, page-table walking, the heap, and VMA bookkeeping.

## Physical memory

Limine supplies a memory map. Chiron copies it into a bitmap frame allocator
before any other subsystem allocates:

```text
physical address space (QEMU example)
0x00000000 +----------------------+
           | usable RAM           |  frames handed out from a 1-bit-per-4K map
0x00100000 | ...                  |
           | kernel image         |  MEMMAP_EXECUTABLE_AND_MODULES
           | framebuffer          |  MEMMAP_FRAMEBUFFER (mapped WC separately)
           | ACPI NVS/reclaimable |
0x20000000 +----------------------+
0x80000000 | framebuffer aperture |
0xFEC00000 | APIC/IOAPIC/HPET     |  mapped UC at 0xffff_c000_0000_0000
0xFF000000 +----------------------+
```

* `PhysAddr` rejects values above 52 bits.
* The bitmap covers up to 8 GiB (`32768` words). Larger machines keep the
  excess reserved until the bitmap itself can be placed in reclaimed memory.
* Every allocated frame is zeroed through the HHDM before it is returned.
* `free` classifies unaligned, out-of-range, non-usable, and double frees.
* Bootloader-reclaimable regions stay reserved until the kernel runs on its own
  stack and page tables, has copied every Limine response, and has no pointer
  into bootloader memory. `mm::frame::reclaim_bootloader()` runs once, after
  ACPI/APIC/framebuffer initialisation, and only then frees those frames.

## Virtual layout

No recursive mapping is used (ADR-0008). Page tables are reached through the
HHDM and their physical root frame.

```text
0xffff8000_00000000  HHDM: physical 0..max, RW+NX (1 GiB/2 MiB/4 KiB pages)
0xffffb000_00000000  framebuffer window, WC+NX
0xffffc000_00000000  MMIO window, 1 GiB of virtual space, per-device UC/WC+NX
0xffffd000_00000000  kernel stacks: guard page + stack, RW+NX
0xffffe000_00000000  kernel heap, 1 GiB virtual, pages on demand
0xffffffff_80000000  kernel image (below)
```

Kernel image permissions:

| Range | Permissions |
| --- | --- |
| `.text` | read + execute, no write |
| `.rodata` (including `.ex_table`) | read, NX |
| `.data` / `.bss` / requests | read + write, NX |

The HHDM alias of the image is remapped read-only + NX so the direct map is not
a writable alias of executable code.

### Page-table walk

Four levels, 9 bits each. `VirtAddr::indices()` returns
`[PML4, PDPT, PD, PT]`.

```text
CR3 -> PML4[511:39] -> PDPT[38:30] -> PD[29:21] -> PT[20:12] -> offset[11:0]
          |               |              |             |
          |               |              |             +-- 4 KiB leaf
          |               |              +-- 2 MiB leaf if PS=1
          |               +-- 1 GiB leaf if PS=1
          +-- entry flags: P, RW, US, PWT, PCD, A, D, PAT, G, NX
```

A leaf at any level can be split. `PageTable::map`/`protect`/`unmap` split
1 GiB into 2 MiB and 2 MiB into 4 KiB tables on demand, preserving the parent's
address, permission bits, NX, and PAT memory type. A failed split leaves the
large mapping intact.

The kernel activates the tree with a trampoline that writes `CR3`, switches
`RSP` to the new stack, and jumps to the continuation. No memory access happens
between the two instructions; the continuation is mapped identically in both
trees. The abandoned Limine PML4 is then zeroed through the HHDM and the
bootloader-reclaimable regions are released.

### Cache types

`IA32_PAT` is programmed as WB/WT/UC-/UC/WC/UC/UC/UC:

| Mapping | PTE bits |
| --- | --- |
| RAM, stacks, heap | default (WB) |
| device registers | PWT + PCD (UC) |
| framebuffer | PAT (index 4, WC) |

## Kernel stacks

Each stack is an unmapped guard page followed by the mapped pages. Stacks grow
down, so an overflow hits the guard instead of the adjacent object. `RSP0` for
ring-3 interrupts and IST1–IST4 for `#DF`, NMI, `#MC`, and `#PF` come from the
same allocator. `#PF` uses its own IST so a kernel stack overflow is still
deliverable; the handler recognises a `CR2` inside a recorded guard and prints a
`KERNEL STACK OVERFLOW` diagnostic.

## Heap

`centaur-mm::heap` is generic over `HeapBackend`:

```text
slab page (4 KiB)
+----------------------+ 0
| 48-byte header       |   magic, class, block size, count, next slab
+----------------------+ 48
| block 0              |   free link at block end (or 0xAA poisoned data)
| block 1              |
| ...                  |
+----------------------+ 4096
```

* Classes: 16, 32, 64, 128, 256, 512, 1024, 2048 bytes.
* Large objects use consecutive 4 KiB runs with a 64-byte header and a
  back-pointer before the user address.
* The kernel backend keeps a 32 KiB run bitmap over a 1 GiB virtual region, so
  freed large runs are reused rather than leaking virtual address space.
* Debug builds poison fresh/freed memory (`0xAA`/`0xCC`) and check an 8-byte red
  zone; release builds compile the checks out.
* `GlobalAlloc` is an IRQ-safe lock around the heap. `alloc_error_handler`
  panics with live, peak, slab, and corruption counters.

## Address spaces and user memory

An `AddressSpace` allocates a new PML4 and copies entries 256..511 from the
kernel root. Its lower half is private. `VmaTree` (a `BTreeMap` keyed by start)
records permissions and backing kind:

* `map_anon` records a demand-zero range; nothing is mapped until a fault.
* `map_phys` maps a physical range eagerly.
* `unmap`/`protect` split at the boundaries and merge adjacent compatible VMAs.

The `#PF` handler maps an anonymous page on first touch. A write to a read-only
VMA is not demand-zero; it returns to the faulting instruction's fixup.

### `copy_from_user` / `copy_to_user`

Pointers are validated as canonical, inside the low half, and wholly below
`USER_SPACE_END`. The copy loops are naked assembly with one `.ex_table` entry
per faulting load/store. A fault redirects `RIP` to the fixup, which clears
`AC` and returns the number of bytes not copied; the wrapper reports a
`UserFault` (errno `EFAULT`). `STAC`/`CLAC` are only executed when SMAP is
enabled, and interrupts are disabled around the copy so `AC` cannot leak into a
handler. The trap dispatcher also executes `CLAC` before any Rust handler.

## Limitations

* The frame bitmap covers 8 GiB; larger RAM is partly reserved until the
  bitmap can be placed in reclaimed memory.
* Slab pages never shrink.
* There is no swap, file-backed VMA, or `mmap` syscall. User mappings are
  anonymous demand-zero ranges or VMO-backed ranges.
* The HHDM maps physical memory RW+NX, with the kernel-image alias made R+NX.
* Kernel code is not preemptible; a thread switches only at a scheduling
  point, a blocking call, or an interrupt return.

## Self-tests

The normal boot prints `QTEST:` markers for the frame allocator, page-table API,
guard pages, heap smoke test, 10 s mixed-size stress, address-space isolation,
demand-zero faults, and the `EFAULT` path. Dedicated qtest cases write to a
read-only page (`#PF` error `0x3`) and overflow a guarded kernel stack.
