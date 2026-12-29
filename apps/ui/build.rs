fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=wingfind.rc");
        println!("cargo:rerun-if-changed=../../assets/branding/wingfind.ico");
        embed_resource::compile("wingfind.rc", embed_resource::NONE)
            .manifest_required()
            .expect("embed WingFind application icon");
    }
}
