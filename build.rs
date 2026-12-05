use shadow_rs::ShadowBuilder;
use std::path::Path;
use std::process::Command;

fn main() {
    ShadowBuilder::builder().build().unwrap();
    ui_assets();
}

/// npm files `skate ui` embeds, and where they go under `src/ui/static/`.
const UI_ASSETS: &[(&str, &str)] = &[
    ("node_modules/htmx.org/dist/htmx.min.js", "htmx.min.js"),
    ("node_modules/htmx.org/LICENSE", "htmx.LICENSE"),
    ("node_modules/htmx-ext-sse/dist/sse.min.js", "sse.min.js"),
    ("node_modules/htmx-ext-sse/LICENSE", "sse.LICENSE"),
];

/// Copies the UI's npm dependencies into `src/ui/static/`, which is gitignored, running
/// `npm ci` first when `node_modules` is missing. Writes only files whose contents differ,
/// so an unchanged build doesn't mark the package dirty and rebuild forever.
fn ui_assets() {
    if UI_ASSETS.iter().any(|(from, _)| !Path::new(from).exists()) {
        let status = Command::new("npm")
            .args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"])
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => panic!("`npm ci` failed ({s}); the UI's npm dependencies are needed to build"),
            Err(e) => panic!(
                "the UI's npm dependencies are missing and `npm` could not run ({e}); \
                 install Node.js and run `npm ci` in the repository root"
            ),
        }
    }
    let dir = Path::new("src/ui/static");
    std::fs::create_dir_all(dir).expect("failed to create src/ui/static");
    for (from, to) in UI_ASSETS {
        let content = std::fs::read(from).unwrap_or_else(|e| panic!("failed to read {from}: {e}"));
        let dest = dir.join(to);
        if std::fs::read(&dest).ok().as_deref() != Some(content.as_slice()) {
            std::fs::write(&dest, content)
                .unwrap_or_else(|e| panic!("failed to write {}: {e}", dest.display()));
        }
    }
}
