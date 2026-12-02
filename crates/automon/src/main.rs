//! `automon.exe`: with arguments the CLI (attached to the parent console),
//! without arguments the window.

#![windows_subsystem = "windows"]

fn main() {
    if std::env::args_os().len() > 1 {
        automon::sys::attach_parent_console();
        let code = automon::cli::main();
        std::process::exit(code);
    }
    let path = automon_core::Settings::default_path();
    if let Err(e) = automon::gui::run(path) {
        automon::gui::show_fatal_error(&format!("{e:#}"));
        std::process::exit(1);
    }
}
