fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("интерфейс не собрался");

    // иконка и описание .exe
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        // так программа называется в диспетчере задач
        res.set("FileDescription", "gydm downloader");
        res.set("ProductName", "GYDM");
        res.set("CompanyName", "GYDM");
        res.set("OriginalFilename", "gydm.exe");
        res.set("LegalCopyright", "MIT");
        res.set_language(0x0419);
        if let Err(e) = res.compile() {
            println!("cargo:warning=ресурсы Windows не собрались: {e}");
        }
    }
}
