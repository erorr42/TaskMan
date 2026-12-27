//! Вкладывает в exe значок и название. app.res собран из app.rc командой `rc /fo app.res app.rc`.
//! Ещё задаёт, где Windows ищет библиотеки программы.

fn main() {
    println!("cargo:rerun-if-changed=assets/app.res");
    let folder = std::env::var("CARGO_MANIFEST_DIR").expect("задаёт cargo");
    println!("cargo:rustc-link-arg-bins={folder}\\assets\\app.res");
    // Библиотеки Windows берутся только из System32 (LOAD_LIBRARY_SEARCH_SYSTEM32), а не из папки
    // программы: иначе в «Загрузках» рядом с ней могла бы лежать чужая version.dll.
    // Здесь, а не в .cargo/config.toml: те параметры release.ps1 заменяет своими.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
}
