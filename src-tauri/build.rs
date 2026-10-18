fn main() {
    // Every executable this crate produces (the app BIN *and* the lib's
    // unit-test exe) imports TaskDialogIndirect from comctl32.dll (via the
    // muda / tauri-runtime-wry dependencies). That export only exists in
    // Common-Controls v6, which a process only binds when its embedded
    // manifest declares the `Microsoft.Windows.Common-Controls` side-by-side
    // assembly — otherwise the loader binds comctl32 5.82 and the process
    // fails to START with STATUS_ENTRYPOINT_NOT_FOUND (0xC0000139); `cargo
    // test` then reports "test exited abnormally" with no test output.
    //
    // tauri_build normally embeds that manifest for the BIN only (via a
    // compiled resource + cargo:rustc-link-arg-bins), leaving the test exe
    // without one, and a second embedded manifest on the bin would be a
    // duplicate-resource link error. So: disable tauri's bin-scoped manifest
    // and embed the same manifest once for EVERY link target instead.
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        let manifest = concat!(
            "<?xml version='1.0' encoding='UTF-8' standalone='yes'?>\n",
            "<assembly xmlns='urn:schemas-microsoft-com:asm.v1' manifestVersion='1.0'>\n",
            "  <dependency>\n",
            "    <dependentAssembly>\n",
            "      <assemblyIdentity type='win32' name='Microsoft.Windows.Common-Controls' ",
            "version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' ",
            "language='*'/>\n",
            "    </dependentAssembly>\n",
            "  </dependency>\n",
            "</assembly>\n",
        );
        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR set by cargo");
        let path = std::path::Path::new(&out_dir).join("xbr-common-controls.manifest");
        if std::fs::write(&path, manifest).is_ok() {
            println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
            println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", path.display());
            // Same content tauri-build's default app manifest declares; we
            // embed it ourselves above, so stop tauri from embedding a second
            // copy into the bin (duplicate RT_MANIFEST = LNK1123).
            let attrs = tauri_build::Attributes::new()
                .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
            tauri_build::try_build(attrs).expect("failed to run tauri-build");
            return;
        }
    }
    tauri_build::build()
}
