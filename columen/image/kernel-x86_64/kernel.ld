/* Columen's kernel image: linked for the last 2 GiB of the address
   space (columen_hal::x86_64::paging::IMAGE), in three parts that each begin
   at a page: code, what is only read, what is written. The loader
   maps each as its flags say and refuses a part that is writable and
   executable. */
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data   PT_LOAD FLAGS(6);
}

SECTIONS
{
    . = 0xffffffff80000000;

    .text : ALIGN(4096) { *(.text .text.*) } :text

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
        *(.data.rel.ro .data.rel.ro.*)
        /* Filled in by the linker and never written again. */
        *(.got .got.*)
    } :rodata

    .data : ALIGN(4096) {
        *(.data .data.*)
    } :data

    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.eh_frame .eh_frame_hdr)
        *(.comment)
        *(.note .note.*)
    }
}
