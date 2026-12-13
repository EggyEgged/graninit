//! Freestanding entry point for `graninit-compat`.

#![no_std]
#![no_main]

use core::arch::naked_asm;

#[no_mangle]
#[link_section = ".text.start"]
#[unsafe(naked)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        "mov rdi, rsp",
        "and rsp, -16",
        "call {entry}",
        entry = sym graninit_compat::entry,
    )
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    graninit::report_panic(info)
}
