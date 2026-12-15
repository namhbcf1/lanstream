fn main() {
    println!("cargo:rerun-if-changed=assets/lanstream.ico");
    if cfg!(target_os = "windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/lanstream.ico");
        if let Err(err) = res.compile() {
            panic!("Failed to compile Windows icon resource: {err}");
        }
    }
}
