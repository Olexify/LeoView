fn main() {
    println!("cargo:rerun-if-changed=assets/leoview.ico");
    println!("cargo:rerun-if-changed=assets/types");
    if std::path::Path::new("assets/leoview.ico").exists() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/leoview.ico").set("FileDescription", "LeoView").set("ProductName", "LeoView");
        // Two per line of types.txt, from 100 on: the file icon and the tag for thumbnails (see `Kind` in shell.rs).
        let types = std::fs::read_to_string("assets/types/types.txt").expect("types.txt");
        for (i, l) in types.lines().filter(|l| !l.starts_with('#')).enumerate() {
            let tag = l.split(' ').next().unwrap();
            res.set_icon_with_id(&format!("assets/types/{tag}.ico"), &(100 + i * 2).to_string());
            res.set_icon_with_id(&format!("assets/types/{tag}_tag.ico"), &(101 + i * 2).to_string());
        }
        res.compile().expect("icon");
    }
}
