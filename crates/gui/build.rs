fn main() {
    // include_str!/include_dir! do not register their inputs with cargo:
    // re-embed the shim, panels and default config when they change.
    println!("cargo:rerun-if-changed=panel-shim");
    println!("cargo:rerun-if-changed=default-config");
    println!("cargo:rerun-if-changed=frontend/dist");

    // The tauri context macro requires `frontendDist` to exist at compile
    // time; a placeholder keeps plain `cargo build` working before the
    // frontend has been built (`npm --prefix frontend run build`).
    let dist = std::path::Path::new("frontend/dist");
    if !dist.join("index.html").exists() {
        std::fs::create_dir_all(dist).expect("create frontend/dist");
        std::fs::write(
            dist.join("index.html"),
            "<!doctype html><!-- placeholder: run `npm run build` in frontend/ -->\n",
        )
        .expect("write placeholder index.html");
    }
    embed_pdfjs();
    tauri_build::build();
}

/// PDF.js, which draws a PDF's pages where the web view decodes (doc "Decoding
/// media in the web view"), is the workspace's npm dependency: its two built
/// files are copied into `OUT_DIR` and embedded from there. Before `npm ci` has
/// run, a stand-in that says so keeps a plain `cargo build` working, as the
/// placeholder `frontend/dist` does.
fn embed_pdfjs() {
    let build = std::path::Path::new("../../node_modules/pdfjs-dist/build");
    println!("cargo:rerun-if-changed={}", build.display());
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    for (from, to) in [("pdf.min.mjs", "pdf.mjs"), ("pdf.worker.min.mjs", "pdf.worker.mjs")] {
        let source = build.join(from);
        if source.exists() {
            std::fs::copy(&source, out.join(to)).expect("copy PDF.js");
        } else {
            std::fs::write(
                out.join(to),
                "throw new Error('PDF.js is not built in: run `npm ci` at the workspace root');\n",
            )
            .expect("write the PDF.js stand-in");
        }
    }
}
