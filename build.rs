//! Вкладывает в exe значок и название. app.res собран из app.rc командой `rc /fo app.res app.rc`.

fn main() {
    println!("cargo:rerun-if-changed=assets/app.res");
    let folder = std::env::var("CARGO_MANIFEST_DIR").expect("задаёт cargo");
    println!("cargo:rustc-link-arg-bins={folder}\\assets\\app.res");
}
