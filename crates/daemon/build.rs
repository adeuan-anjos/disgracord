//! Embute o ícone e a versão no executável.

fn main() {
    for file in ["disgracord.rc", "disgracord.ico"] {
        println!("cargo:rerun-if-changed=../../assets/{file}");
    }
    let macros = [
        "DAEMON".to_owned(),
        format!("VERSION=\"{}\"", env!("CARGO_PKG_VERSION")),
        concat!("VERSION_MAJOR=", env!("CARGO_PKG_VERSION_MAJOR")).to_owned(),
        concat!("VERSION_MINOR=", env!("CARGO_PKG_VERSION_MINOR")).to_owned(),
        concat!("VERSION_PATCH=", env!("CARGO_PKG_VERSION_PATCH")).to_owned(),
    ];
    embed_resource::compile_for("../../assets/disgracord.rc", ["disgracord-daemon"], macros)
        .manifest_required()
        .expect("não foi possível embutir o ícone do Disgraçord");
}
