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

/// The compilers for `src/ui/ts/` and `src/ui/scss/`, from npm's dev dependencies.
const COMPILERS: &[&str] = &[
    "node_modules/typescript/package.json",
    "node_modules/sass/package.json",
];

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
    let needed = UI_ASSETS
        .iter()
        .map(|(from, _)| *from)
        .chain(COMPILERS.iter().copied());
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

/// Sources `npm run build` compiles, and what it writes under `src/ui/static/`.
const UI_SOURCES: &[&str] = &["src/ui/ts", "src/ui/scss"];
const UI_OUTPUTS: &[&str] = &["src/ui/static/ui.js", "src/ui/static/skate.css"];

/// Compiles `src/ui/ts/` to `ui.js` and `src/ui/scss/` to `skate.css` with `npm run build`,
/// but only when a source is newer than an output: rewriting them on every build would make
/// cargo see a change and build again next time. Where npm can't run (a cross container,
/// the Lima VM) it uses the outputs that are there, which the host built.
fn ui_script() {
    let newest_source = UI_SOURCES
        .iter()
        .filter_map(|dir| newest(Path::new(dir)))
        .max();
    let oldest_output = UI_OUTPUTS
        .iter()
        .map(|out| std::fs::metadata(out).and_then(|m| m.modified()).ok())
        .collect::<Option<Vec<_>>>()
        .and_then(|times| times.into_iter().min());
    let stale = match (newest_source, oldest_output) {
        (Some(source), Some(built)) => source > built,
        _ => true,
    };
    if !stale {
        return;
    }
    let all_built = UI_OUTPUTS.iter().all(|out| Path::new(out).exists());
    match Command::new("npm")
        .args(["run", "--silent", "build"])
        .status()
    {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("compiling the UI's TypeScript and SCSS with `npm run build` failed ({s})"),
        Err(e) if all_built => {
            println!(
                "cargo:warning=npm could not run ({e}); using the existing ui.js and skate.css"
            )
        }
        Err(e) => panic!(
            "src/ui/static/ui.js or skate.css is missing and `npm` could not run ({e}); \
             install Node.js and run `npm ci && npm run build` in the repository root"
        ),
    }
}

/// The newest modification time of any file under `dir`.
fn newest(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if meta.is_dir() {
                newest(&e.path())
            } else {
                meta.modified().ok()
            }
        })
        .max()
}
