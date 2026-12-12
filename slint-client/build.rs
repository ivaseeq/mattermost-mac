fn main() {
    println!("cargo:rerun-if-env-changed=SLINT_EMIT_DEBUG_INFO");
    slint_build::compile("ui/app.slint").expect("compile Postroom interface");
}
