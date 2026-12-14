fn main() {
    // Embed Windows resources (version info) only on Windows
    if cfg!(target_os = "windows") {
        let mut res = winres::WindowsResource::new();

        let ver = env!("CARGO_PKG_VERSION");

        res.set("FileVersion", ver);
        res.set("ProductVersion", ver);

        res.set("FileDescription", "upscript - script-driven application updater");
        res.set("ProductName", "upscript");

        // res.set_icon("icon.ico");

        res.compile().unwrap();
    }
}
