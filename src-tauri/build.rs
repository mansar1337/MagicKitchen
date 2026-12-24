fn main() {
    // APKEditor.jar — обязательная зависимость для работы с apk: через
    // неё идут разбор dex и ресурсов и сборка. Проверяем до сборки, чтобы
    // приложение не собралось без рабочего jar, и пересобираем ресурс при
    // его обновлении.
    let jar = std::path::Path::new("../tools/APKEditor.jar");
    if !jar.is_file() {
        panic!(
            "tools/APKEditor.jar is missing; run `node scripts/fetch-dependencies.mjs` in the project root"
        );
    }
    println!("cargo:rerun-if-changed=../tools/APKEditor.jar");

    // Примеры плагинов поставляются ресурсами приложения; без них
    // встроенная библиотека окажется пустой.
    let plugins = std::path::Path::new("resources/plugins");
    for file in [
        "plugins.json",
        "coloros16-hals.zip",
        "coloros17-engineer-hal.zip",
    ] {
        let path = plugins.join(file);
        if !path.is_file() {
            panic!("src-tauri/resources/plugins/{} is missing", file);
        }
        println!("cargo:rerun-if-changed={}", path.display());
    }
    tauri_build::build()
}
