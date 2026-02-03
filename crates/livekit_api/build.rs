fn main() {
    match protoc_bin_vendored::protoc_bin_path() {
        Ok(path) => {
            println!("cargo:warning=Using vendored protoc: {}", path.display());
            unsafe { std::env::set_var("PROTOC", path) };
        }
        Err(err) => {
            println!("cargo:warning=Failed to locate vendored protoc: {err}");
        }
    };
    prost_build::Config::new()
        .type_attribute("SendDataResponse", "#[allow(clippy::empty_docs)]")
        .compile_protos(
            &["vendored/protocol/livekit_room.proto"],
            &["vendored/protocol"],
        )
        .unwrap();
}
