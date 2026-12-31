use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=src/lib.rs");

    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
    );
    let out_cs = manifest_dir
        .join("..")
        .join("..")
        .join("gui")
        .join("VeloSpace.App")
        .join("Interop")
        .join("NativeMethods.g.cs");

    if let Some(parent) = out_cs.parent() {
        std::fs::create_dir_all(parent).expect("failed to create Interop directory");
    }

    csbindgen::Builder::default()
        .input_extern_file("src/lib.rs")
        .csharp_dll_name("velospace_ffi")
        .csharp_namespace("VeloSpace.App.Interop")
        .csharp_class_name("NativeMethods")
        .csharp_use_function_pointer(false)
        .generate_csharp_file(&out_cs)
        .expect("csbindgen failed to generate NativeMethods.g.cs");
}
