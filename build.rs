use std::{env, fs, path::Path};

fn main() {
    let out = env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=ui");

    let mut assets = Vec::new();
    for name in ["index.html", "app.js", "style.css"] {
        let source = Path::new("ui").join(name);
        let expression = if source.is_file() {
            format!(
                "include_str!({:?})",
                fs::canonicalize(source).unwrap().to_string_lossy()
            )
        } else {
            format!("{:?}", format!("/* ui/{name} is missing from this build */"))
        };
        assets.push((name.to_owned(), expression));
    }
    let ui = Path::new("ui");
    if ui.is_dir() {
        for entry in fs::read_dir(ui).unwrap() {
            let path = entry.unwrap().path();
            let is_asset = path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| matches!(extension.to_str(), Some("html" | "css" | "js")));
            if is_asset {
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                if !assets.iter().any(|(known, _)| known == &name) {
                    assets.push((
                        name,
                        format!(
                            "include_str!({:?})",
                            fs::canonicalize(path).unwrap().to_string_lossy()
                        ),
                    ));
                }
            }
        }
    }
    let modules = ui.join("modules");
    if modules.is_dir() {
        for entry in fs::read_dir(modules).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() && path.extension().is_some_and(|extension| extension == "js") {
                let name = path.file_name().unwrap().to_string_lossy();
                assets.push((
                    format!("modules/{name}"),
                    format!(
                        "include_str!({:?})",
                        fs::canonicalize(path).unwrap().to_string_lossy()
                    ),
                ));
            }
        }
    }
    assets.sort_by(|left, right| left.0.cmp(&right.0));
    let rows = assets
        .into_iter()
        .map(|(name, expression)| format!("    ({name:?}, {expression}),\n"))
        .collect::<String>();
    fs::write(
        Path::new(&out).join("ui_assets.rs"),
        format!("static UI_ASSETS: &[(&str, &str)] = &[\n{rows}];\n"),
    )
    .unwrap();
}
