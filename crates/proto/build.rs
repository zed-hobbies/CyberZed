fn main() {
    println!("cargo:rerun-if-changed=proto");
    let mut build = prost_build::Config::new();
    match protoc_bin_vendored::protoc_bin_path() {
        Ok(path) => {
            println!("cargo:warning=Using vendored protoc: {}", path.display());
            unsafe { std::env::set_var("PROTOC", path) };
        }
        Err(err) => {
            println!("cargo:warning=Failed to locate vendored protoc: {err}");
        }
    };
    build
        .type_attribute(".", "#[derive(serde::Serialize, serde::Deserialize)]")
        .type_attribute("ProjectPath", "#[derive(Hash, Eq)]")
        .type_attribute("Anchor", "#[derive(Hash, Eq)]")
        .compile_protos(&["proto/zed.proto"], &["proto"])
        .unwrap();
}
