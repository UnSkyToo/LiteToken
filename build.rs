use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=assets/LiteToken.rc");
    println!("cargo:rerun-if-changed=assets/LiteToken.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    #[cfg(feature = "slint-ui")]
    slint_build::compile_with_config(
        "src/ui/overview.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent".into()),
    )
    .expect("Could not compile the Slint dashboard");

    let target = env::var("TARGET").expect("Cargo did not set TARGET");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo did not set OUT_DIR"));
    let resource = output.join("LiteToken.res");
    let mut compiler = find_msvc_tools::find(&target, "rc.exe")
        .expect("Install the Windows SDK resource compiler (rc.exe) to build LiteToken");
    let status = compiler
        .current_dir("assets")
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg("LiteToken.rc")
        .status()
        .expect("Could not run the Windows SDK resource compiler");
    assert!(
        status.success(),
        "Could not compile the LiteToken icon resource"
    );
    println!("cargo:rustc-link-arg-bin=LiteToken={}", resource.display());
}
