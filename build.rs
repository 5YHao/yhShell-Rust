fn main() {
    println!("cargo:rerun-if-changed=web/assets/Shell.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("web/assets/Shell.ico");
        resource.set("ProductName", "yhShell Rust");
        resource.set("FileDescription", "yhShell Rust SSH Client");
        if let Err(error) = resource.compile() {
            println!("cargo:warning=Windows icon resource: {error}");
        }
    }
}
