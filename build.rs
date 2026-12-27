use std::env;

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-light".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();

    println!("cargo:rerun-if-changed=assets/hywoa.rc");
    println!("cargo:rerun-if-changed=assets/hywoa.manifest");
    println!("cargo:rerun-if-changed=assets/logo.ico");
    println!("cargo:rerun-if-changed=assets/logo.png");

    let is_release = env::var("PROFILE").as_deref() == Ok("release");
    if is_release {
        embed_resource::compile("assets/hywoa.rc", &["HYWOA_RELEASE"])
            .manifest_optional()
            .unwrap();
    } else {
        embed_resource::compile("assets/hywoa.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}
