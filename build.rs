//! Links the freestanding binary with `link/cold.ld`, which moves code only
//! the command-line tool runs out of PID 1's way (see that file). Host builds
//! (the unit tests) are untouched.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=link/cold.ld");
    if std::env::var("TARGET").as_deref() == Ok("x86_64-unknown-none") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
        println!("cargo:rustc-link-arg-bin=graninit=-T{dir}/link/cold.ld");
    }
}
