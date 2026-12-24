// Embeds the icon and version info into the Windows exe. GPUI embeds the manifest.
fn main() {
    println!("cargo:rerun-if-changed=windows/app.rc");
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("windows/app.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compiling windows/app.rc failed");
    }
}
