/* Chiron kernel linker script.
 *
 * The kernel is a higher-half x86-64 ELF linked at the base of the topmost
 * 2 GiB of the address space. Program headers are split by permission so no
 * segment is both writable and executable (no RWX).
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
        __rodata_end = .;
    } :rodata

    .data : ALIGN(4096) {
        __data_start = .;
        /* Bootloader requests. KEEP so --gc-sections never drops them, and
         * the markers must stay contiguous and first so Limine can scan them. */
        KEEP(*(.requests_start))
        KEEP(*(.requests))
        KEEP(*(.requests_end))
        *(.data .data.*)
        __data_end = .;
    } :data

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
