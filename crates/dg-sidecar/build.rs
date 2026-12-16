fn main() {
    #[cfg(target_os = "linux")]
    {
        // Resolve libcef.so and sibling CEF shared libraries from the same
        // directory as dg-sidecar / dg-sidecar-helper (PluginData/Sidecar/)
        // without requiring LD_LIBRARY_PATH.
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    }
}
