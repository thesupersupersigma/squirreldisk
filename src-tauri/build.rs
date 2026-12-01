fn main() {
  // Must come before the import libraries of the windows crates: they can resolve
  // WaitOnAddress to vertdll.dll, which only exists for enclaves, and the app crashes.
  if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
    println!("cargo:rustc-link-lib=synchronization");
  }
  tauri_build::build()
}
