fn main() {
    if std::env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some("windows".as_ref()) {
        embed_windows_icon();
    }
}

#[cfg(windows)]
fn embed_windows_icon() {
    use std::path::PathBuf;

    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is always set by Cargo"),
    );
    let icon_path = manifest_dir.join("icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=icon.ico");

    if !icon_path.is_file() {
        panic!("Missing icon file: {}", icon_path.display());
    }

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let rc_path = out_dir.join("koharu-auto-gui.rc");
    // Windows rc.exe accepts forward slashes cleanly and avoids escape ambiguity.
    let rc_icon_path = icon_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 ICON \"{rc_icon_path}\"\n");
    std::fs::write(&rc_path, rc_content).expect("failed to write generated .rc file");

    embed_resource::compile_for(&rc_path, ["koharu-auto-gui"], embed_resource::NONE)
        .manifest_required()
        .expect("failed to embed Windows icon resource for koharu-auto-gui");
}

#[cfg(not(windows))]
fn embed_windows_icon() {}
