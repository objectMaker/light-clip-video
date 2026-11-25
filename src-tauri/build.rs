fn main() {
    let profile = std::env::var("PROFILE").unwrap_or_default();
    if profile == "release" && !std::path::Path::new("../web/dist/index.html").is_file() {
        panic!(
            "Release build requires ../web/dist/index.html. Use `pnpm tauri build` (or `npm run tauri build`) so frontend assets are bundled."
        );
    }
    tauri_build::build()
}
