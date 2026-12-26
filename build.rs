use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[path = "locales/build.rs"]
mod locales;

// Slint can embed the PNG frames from the Windows icon without a runtime ICO decoder.
fn prepare_ui_icons(output: &Path) {
    let ico = fs::read("assets/LiteToken.ico").expect("Could not read LiteToken.ico");
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let (entries, _) = ico[6..6 + count * 16].as_chunks::<16>();
    for size in [20, 24, 96] {
        let entry = entries
            .iter()
            .find(|entry| entry[..2] == [size, size])
            .unwrap_or_else(|| panic!("LiteToken.ico is missing its {size}px frame"));
        let len = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        let png = &ico[offset..][..len];
        assert!(
            png.starts_with(b"\x89PNG\r\n\x1a\n"),
            "Expected a PNG frame at {size}px in LiteToken.ico"
        );
        fs::write(output.join(format!("LiteToken-{size}.png")), png)
            .expect("Could not prepare the embedded LiteToken icon");
    }
}

fn main() {
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo did not set OUT_DIR"));
    locales::compile(&output);
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/LiteToken.rc");
    println!("cargo:rerun-if-changed=assets/LiteToken.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    prepare_ui_icons(&output);
    slint_build::compile_with_config(
        "src/ui/overview.slint",
        slint_build::CompilerConfiguration::new()
            .with_style("fluent".into())
            .with_include_paths(vec![output.clone()]),
    )
    .expect("Could not compile the LiteToken Slint UI");

    let target = env::var("TARGET").expect("Cargo did not set TARGET");
    // Use the same package version for the About dialog and Windows Explorer.
    fs::write(
        output.join("LiteTokenVersion.h"),
        format!(
            "#define LITETOKEN_VERSION {},{},{},0\n#define LITETOKEN_VERSION_TEXT \"{}\"\n",
            env!("CARGO_PKG_VERSION_MAJOR"),
            env!("CARGO_PKG_VERSION_MINOR"),
            env!("CARGO_PKG_VERSION_PATCH"),
            env!("CARGO_PKG_VERSION"),
        ),
    )
    .expect("Could not write the Windows version header");
    let resource = output.join("LiteToken.res");
    let mut compiler = find_msvc_tools::find(&target, "rc.exe")
        .expect("Install the Windows SDK resource compiler (rc.exe) to build LiteToken");
    let status = compiler
        .current_dir("assets")
        .arg("/nologo")
        .arg("/i")
        .arg(&output)
        .arg("/fo")
        .arg(&resource)
        .arg("LiteToken.rc")
        .status()
        .expect("Could not run the Windows SDK resource compiler");
    assert!(
        status.success(),
        "Could not compile the LiteToken resources"
    );
    println!("cargo:rustc-link-arg-bin=LiteToken={}", resource.display());
}
