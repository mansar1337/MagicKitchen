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

    // Встроенные плагины — самостоятельные zip-архивы в resources/plugins.
    // Список не зашит в код: любой добавленный сюда *.zip автоматически
    // попадает в ресурсы приложения и пересобирает build script.
    let plugins = std::path::Path::new("resources/plugins");
    if !plugins.is_dir() {
        panic!("src-tauri/resources/plugins is missing");
    }
    let mut archives = 0usize;
    for entry in std::fs::read_dir(plugins)
        .unwrap_or_else(|err| panic!("cannot read {}: {}", plugins.display(), err))
    {
        let path = entry
            .unwrap_or_else(|err| panic!("cannot read plugin entry: {}", err))
            .path();
        let is_zip = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("zip"))
            .unwrap_or(false);
        if is_zip && path.is_file() {
            archives += 1;
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    if archives == 0 {
        panic!("src-tauri/resources/plugins contains no plugin archives");
    }
    println!("cargo:rerun-if-changed={}", plugins.display());
    tauri_build::build()
}
