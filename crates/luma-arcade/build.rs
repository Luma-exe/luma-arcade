fn main() {
    println!("cargo:rerun-if-changed=assets/luma-arcade.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/luma-arcade.ico");
        res.set("FileDescription", "Luma Arcade");
        res.set("ProductName", "Luma Arcade");
        if let Err(e) = res.compile() {
            println!("cargo:warning=no app icon: {e}");
        }
    }
}
