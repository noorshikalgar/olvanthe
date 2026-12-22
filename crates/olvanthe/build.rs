//! Windows gives the main thread 1 MB of stack. Debug builds of deep GPUI
//! render trees (the side's database → table → columns) need more, so the
//! app asks for 8 MB, as macOS and Linux give by default.
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") && target.contains("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
}
