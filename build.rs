fn main() {
    println!("cargo:rerun-if-changed=assets/leoview.ico");
    if std::path::Path::new("assets/leoview.ico").exists() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/leoview.ico").set("FileDescription", "LeoView").set("ProductName", "LeoView");
        res.compile().expect("icon");
    }
}
