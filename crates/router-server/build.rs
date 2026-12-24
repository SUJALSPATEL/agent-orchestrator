//! The dashboard is optional: without it the server still offers its API.
fn main() {
    let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dashboard/dist");
    if let Err(error) = std::fs::create_dir_all(&dist) {
        println!(
            "cargo::warning=could not create {}: {error}",
            dist.display()
        );
    }
    println!("cargo::rerun-if-changed={}", dist.display());
}
