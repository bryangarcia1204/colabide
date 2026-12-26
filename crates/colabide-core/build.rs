//! Genera include/colabide_core.h con cbindgen en cada compilación.
fn main() {
    let crate_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let out = std::path::Path::new(&crate_dir).join("include").join("colabide_core.h");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");

    let config = cbindgen::Config::from_root_or_default(&crate_dir);
    match cbindgen::generate_with_config(&crate_dir, config) {
        Ok(bindings) => {
            bindings.write_to_file(out);
        }
        // No romper la compilación de Rust si cbindgen no entiende algo: avisar.
        Err(e) => println!("cargo:warning=cbindgen no pudo generar la cabecera: {e}"),
    }
}
