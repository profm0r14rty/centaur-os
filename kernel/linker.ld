/* Chiron kernel linker script.
 *
 * The kernel is a higher-half x86-64 ELF linked at the base of the topmost
 * 2 GiB of the address space. Program headers are split by permission so no
 * segment is both writable and executable (no RWX).
 *
 * The image is a position-independent executable (ET_DYN) so Limine can apply
 * a KASLR slide. `.dynamic`, `.rela.dyn`, and the symbol/string tables are kept
 * so the bootloader can fix up the absolute pointers the compiler leaves in
 * read-only data (vtables, jump tables) before the image runs.
 */
OUTPUT_FORMAT(elf64-x86-64)
OUTPUT_ARCH(i386:x86-64)
ENTRY(_start)

/* Base virtual address of the higher-half kernel. */
KERNEL_BASE = 0xffffffff80000000;

PHDRS
{
    text    PT_LOAD FLAGS((1 << 0) | (1 << 2)); /* R-X */
    rodata  PT_LOAD FLAGS((1 << 2));            /* R-- */
    data    PT_LOAD FLAGS((1 << 1) | (1 << 2)); /* RW- */
    dynamic PT_DYNAMIC FLAGS((1 << 2));         /* relocation metadata */
}

SECTIONS
{
    . = KERNEL_BASE;

    .text : ALIGN(4096) {
        __text_start = .;
        *(.text .text.*)
        __text_end = .;
    } :text

    .rodata : ALIGN(4096) {
        __rodata_start = .;
        *(.rodata .rodata.*)
        /* Exception fixup pairs (faulting RIP, handler RIP). */
        . = ALIGN(8);
        __ex_table_start = .;
        KEEP(*(.ex_table))
        __ex_table_end = .;
        /* ABI build tag checked by `cargo xtask abi-check`. */
        KEEP(*(.centaur_abi))
        __rodata_end = .;
    } :rodata

    /* Hoofprint event names. The kernel registers names by placing this section
     * at compile time; the trace-control syscall enumerates the bounds. Keep it
     * as its own output section so the linker exports the start/end symbols. */
    .hoofprint : ALIGN(8) {
        __hoofprint_start = .;
        KEEP(*(.hoofprint))
        __hoofprint_end = .;
    } :rodata

    /* Position-independent relocation metadata. These sections have distinct
     * types in the ELF spec, so they cannot be folded into .rodata. Limine
     * reads them while its own mapping is still writable, before the kernel
     * executes. */
    .dynsym : ALIGN(8) { *(.dynsym) } :rodata
    .dynstr : ALIGN(8) { *(.dynstr) } :rodata
    .hash : ALIGN(8) { *(.hash) } :rodata
    .gnu.hash : ALIGN(8) { *(.gnu.hash) } :rodata
    .rela.dyn : ALIGN(8) { *(.rela.dyn) } :rodata
    .rela.plt : ALIGN(8) { *(.rela.plt) } :rodata

    .data : ALIGN(4096) {
        __data_start = .;
        /* Bootloader requests. KEEP so --gc-sections never drops them, and
         * the markers must stay contiguous and first so Limine can scan them. */
        KEEP(*(.requests_start))
        KEEP(*(.requests))
        KEEP(*(.requests_end))
        *(.data .data.*)
        *(.got .got.*)
        __data_end = .;
    } :data

    .dynamic : ALIGN(8) {
        *(.dynamic)
    } :data :dynamic

    .bss : ALIGN(4096) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    } :data
    __kernel_end = .;

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.interp)
    }
}
