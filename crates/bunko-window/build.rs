//! Windows: the program's version block and icon (packaging/windows/resource.rs), so
//! the taskbar and Windows' prompts name it "Mokuro Bunko". Nothing elsewhere.

#[path = "../../packaging/windows/resource.rs"]
mod resource;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../packaging/windows/resource.rs");
    resource::link(
        &resource::Info {
            name: "Mokuro Bunko",
            version: env!("CARGO_PKG_VERSION"),
        },
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/icons/mokuro-bunko.ico"),
    );
}
