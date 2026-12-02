fn main() {
    println!("cargo:rerun-if-changed=pctemp.rc");
    println!("cargo:rerun-if-changed=assets/pctemp.ico");
    embed_resource::compile("pctemp.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
