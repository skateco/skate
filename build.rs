use shadow_rs::ShadowBuilder;
use std::path::Path;
use std::process::Command;

fn main() {
    // Cargo's default ignores gitignored files, so deleting src/ui/static/ wouldn't rerun
    // this script. Watching src/ and the manifests keeps the default's coverage and adds it.
    for path in [
        "src",
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "package.json",
        "package-lock.json",
        "node_modules/.package-lock.json",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    ShadowBuilder::builder().build().unwrap();
    ui_assets();
    ui_script();
}

/// The compiler for `src/ui/ts/`, from npm's dev dependencies.
const TYPESCRIPT: &str = "node_modules/typescript/package.json";

/// npm files `skate ui` embeds, and where they go under `src/ui/static/`.
const UI_ASSETS: &[(&str, &str)] = &[
    ("node_modules/htmx.org/dist/htmx.min.js", "htmx.min.js"),
    ("node_modules/htmx.org/LICENSE", "htmx.LICENSE"),
    ("node_modules/htmx-ext-sse/dist/sse.min.js", "sse.min.js"),
    ("node_modules/htmx-ext-sse/LICENSE", "sse.LICENSE"),
    (
        "node_modules/idiomorph/dist/idiomorph-ext.min.js",
        "idiomorph-ext.min.js",
    ),
    ("node_modules/idiomorph/LICENSE", "idiomorph.LICENSE"),
];

/// Copies the UI's npm dependencies into `src/ui/static/`, which is gitignored, running
/// `npm ci` first when `node_modules` is missing. Writes only files whose contents differ,
/// so an unchanged build doesn't mark the package dirty and rebuild forever.
fn ui_assets() {
    let needed = UI_ASSETS.iter().map(|(from, _)| *from).chain([TYPESCRIPT]);
    if needed.clone().any(|from| !Path::new(from).exists()) {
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

/// Compiles `src/ui/ts/` to `src/ui/static/ui.js` with `npm run build`, but only when a
/// source is newer than `ui.js`: rewriting it on every build would make cargo see a change
/// and build again next time. Where npm can't run (a cross container, the Lima VM) it uses
/// the `ui.js` that's there, which the host built.
fn ui_script() {
    let out = Path::new("src/ui/static/ui.js");
    let newest_source = std::fs::read_dir("src/ui/ts")
        .expect("failed to read src/ui/ts")
        .filter_map(|e| e.ok()?.metadata().ok()?.modified().ok())
        .max();
    let built = std::fs::metadata(out).and_then(|m| m.modified()).ok();
    let stale = match (newest_source, built) {
        (Some(source), Some(built)) => source > built,
        _ => true,
    };
    if !stale {
        return;
    }
    match Command::new("npm")
        .args(["run", "--silent", "build"])
        .status()
    {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("compiling the UI's TypeScript with `npm run build` failed ({s})"),
        Err(e) if out.exists() => {
            println!(
                "cargo:warning=npm could not run ({e}); using the existing {}",
                out.display()
            )
        }
        Err(e) => panic!(
            "src/ui/static/ui.js is missing and `npm` could not run ({e}); \
             install Node.js and run `npm ci && npm run build` in the repository root"
        ),
    }
}
