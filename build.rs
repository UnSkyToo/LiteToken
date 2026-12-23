use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/LiteToken.rc");
    println!("cargo:rerun-if-changed=assets/LiteToken.ico");
    println!("cargo:rerun-if-changed=assets/LiteTokenWindow.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    slint_build::compile_with_config(
        "src/ui/overview.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent".into()),
    )
    .expect("Could not compile the LiteToken Slint UI");

    let target = env::var("TARGET").expect("Cargo did not set TARGET");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo did not set OUT_DIR"));
    // Use the same package version for the About dialog and Windows Explorer.
    std::fs::write(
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
