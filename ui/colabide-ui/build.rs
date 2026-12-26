fn main() {
    slint_build::compile("ui/main.slint").expect("compilar ui/main.slint");

    // Llamadas: puente a libvpx (VP8), contra las cabeceras del sistema.
    println!("cargo:rerun-if-changed=src/call/vpx_shim.c");
    cc::Build::new().file("src/call/vpx_shim.c").warnings(true).compile("colabide_vpx");
    println!("cargo:rustc-link-lib=vpx");

    // Procesado de voz de WebRTC (eco, ruido, ganancia) si están sus cabeceras
    // (Fedora: webrtc-audio-processing-devel). Sin ellas, la llamada funciona igual sin él.
    println!("cargo::rustc-check-cfg=cfg(apm)");
    println!("cargo:rerun-if-changed=src/call/apm_shim.cc");
    if let Ok(out) = std::process::Command::new("pkg-config").args(["--cflags", "--libs", "webrtc-audio-processing-2"]).output()
        && out.status.success()
    {
        let flags = String::from_utf8_lossy(&out.stdout).to_string();
        let mut b = cc::Build::new();
        b.cpp(true).file("src/call/apm_shim.cc").flag_if_supported("-std=c++17").warnings(false).extra_warnings(false);
        for f in flags.split_whitespace() {
            if let Some(i) = f.strip_prefix("-I") {
                b.include(i);
            } else if let Some(d) = f.strip_prefix("-D") {
                let (k, v) = d.split_once('=').map(|(k, v)| (k, Some(v))).unwrap_or((d, None));
                b.define(k, v);
            } else if let Some(l) = f.strip_prefix("-l") {
                println!("cargo:rustc-link-lib={l}");
            } else if let Some(p) = f.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={p}");
            }
        }
        b.compile("colabide_apm");
        println!("cargo:rustc-cfg=apm");
    }
}
