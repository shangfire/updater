fn main() {
    // 只在 Windows 上执行 winres
    if cfg!(target_os = "windows") {
        let mut res = winres::WindowsResource::new();

        let ver = env!("CARGO_PKG_VERSION");

        res.set("FileVersion", ver);
        res.set("ProductVersion", ver);

        res.set("FileDescription", "Updater Tool");
        res.set("ProductName", "Updater");

        // res.set_icon("icon.ico");

        res.compile().unwrap();
    }
}
