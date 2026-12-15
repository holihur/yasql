use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/signal_helper.c");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out.join("signal_helper.o");
    let status = Command::new("cc")
        .args(["-O2", "-c", "src/signal_helper.c", "-o"])
        .arg(&obj)
        .status()
        .expect("failed to invoke cc");
    assert!(status.success(), "failed to compile signal_helper.c");
    println!("cargo:rustc-link-arg-bins={}", obj.display());
}
