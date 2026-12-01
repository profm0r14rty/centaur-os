//! `ctop` utility.

#![no_std]
#![no_main]

#[no_mangle]
extern "C" fn user_main() {
    centaur_utils::ctop::main();
}
