fn main() {
    #[cfg(windows)]
    {
        let icon = "../../assets/icons/app_icon/windows/omnirec.ico";
        println!("cargo:rerun-if-changed=build.rs");
        println!("cargo:rerun-if-changed={icon}");
        println!("cargo:rerun-if-changed=windows.manifest");
        let mut res = tauri_winres::WindowsResource::new();
        res.set_icon(icon);
        res.set_manifest_file("windows.manifest");
        res.set("ProductName", "OmniRec");
        res.set("FileDescription", "OmniRec Setup");
        res.set("CompanyName", "OmniRec");
        if let Err(err) = res.compile() {
            panic!("failed to embed Windows installer resources: {err}");
        }
    }
}
