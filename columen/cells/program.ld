/* A cell's program, the root task's too: linked for 2 MiB, in three
   parts that each begin at a page: code, what is only read, what is
   written. Whoever starts it maps each as its flags say
   (columen_kernel::first for the root task, columen_place for the
   rest) and refuses a part that is writable and executable. */
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data   PT_LOAD FLAGS(6);
}

SECTIONS
{
    . = 0x200000;

    .text : ALIGN(4096) { *(.text .text.*) } :text

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
        *(.data.rel.ro .data.rel.ro.*)
        *(.got .got.*)
    } :rodata

    /* Not `.data`'s own alignment: a program with nothing in it has
       no `.data`, and `.bss` begins the part. */
    . = ALIGN(4096);

    .data : {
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
