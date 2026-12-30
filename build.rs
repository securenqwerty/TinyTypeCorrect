fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        #[cfg(windows)]
        {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("packaging/windows/tinytc.ico");
            res.set("ProductName", "TinyTypeCorrect");
            res.set("FileDescription", "TinyTypeCorrect typing autocorrect");
            if let Err(err) = res.compile() {
                println!("cargo:warning=winresource failed: {err}");
            }
        }
    }
    println!("cargo:rerun-if-changed=packaging/windows/tinytc.ico");
}
