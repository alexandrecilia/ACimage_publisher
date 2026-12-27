fn main() {
    #[cfg(windows)]
    {
        if std::path::Path::new("assets/app_icon.ico").exists() {
            let mut res = winres::WindowsResource::new();
            res.set_icon("assets/app_icon.ico");
            if let Err(e) = res.compile() {
                println!("cargo:warning=Impossible d'intégrer l'icône Windows : {}", e);
            }
        }
    }
}
