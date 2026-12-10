#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod blame_view;
mod diff_view;
mod editor;
mod git;
mod review;
mod syntax;
mod util;

use std::path::PathBuf;

fn main() -> eframe::Result<()> {
    let arg = std::env::args().nth(1);
    if matches!(arg.as_deref(), Some("-h" | "--help")) {
        println!("glint [FOLDER]\n\nA lightweight, git-aware code editor for reviewing code.");
        return Ok(());
    }
    if matches!(arg.as_deref(), Some("-V" | "--version")) {
        println!("glint {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let open = arg.map(PathBuf::from).or_else(|| {
        // Open the current directory when launched from inside a git repository.
        let cwd = std::env::current_dir().ok()?;
        git::Repo::discover(&cwd).map(|r| r.root)
    });

    syntax::warm_up();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Glint")
            .with_app_id("glint")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "glint",
        options,
        Box::new(move |cc| Ok(Box::new(app::GlintApp::new(cc, open)))),
    )
}
