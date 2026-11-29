//! The freestanding program entry point.
//!
//! There is no C runtime: the kernel hands control to `_start` with the
//! initial stack (argc, argv, envp, auxv) in `rsp`.

#![no_std]
#![no_main]

use core::arch::naked_asm;

#[no_mangle]
#[link_section = ".text.start"]
#[unsafe(naked)]
pub extern "C" fn _start() -> ! {
    // rdi = &argc on the initial stack. The ABI expects rsp % 16 == 8 at a
    // function's entry; `call` pushes the return address onto the aligned rsp.
    naked_asm!(
        "mov rdi, rsp",
        "and rsp, -16",
        "call {entry}",
        entry = sym graninit::entry,
    )
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    graninit::report_panic(info)
}
