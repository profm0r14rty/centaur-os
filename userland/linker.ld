/* CentaurOS userland linker script.
 *
 * A static, non-PIE executable linked at the conventional x86-64 load base.
 * Program headers are split by permission so no segment is both writable and
 * executable, matching what the kernel loader requires.
 */
OUTPUT_FORMAT(elf64-x86-64)
OUTPUT_ARCH(i386:x86-64)
ENTRY(_start)

/* Load base virtual address. */
BASE = 0x400000;

PHDRS
{
    text    PT_LOAD FLAGS((1 << 0) | (1 << 2)); /* R-X */
    rodata  PT_LOAD FLAGS((1 << 2));            /* R-- */
    data    PT_LOAD FLAGS((1 << 1) | (1 << 2)); /* RW- */
}

SECTIONS
{
    . = BASE;

    .text : ALIGN(4096) {
        *(.text .text.*)
    } :text

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
        /* ABI build tag checked by `cargo xtask abi-check`. */
        KEEP(*(.centaur_abi))
    } :rodata

    .data : ALIGN(4096) {
        *(.data .data.*)
    } :data

    .bss : ALIGN(4096) {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.interp)
    }
}
