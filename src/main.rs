#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! pdfrs — a native PDF viewer whose whole PDF stack is written from scratch on `std`.

use fpdf_core::{pdf, png, sign, sign_font, sys};

mod app_state;
mod cli;
mod engine;
mod gfx;
mod single_instance;
mod split;
mod tab;
#[cfg(test)]
mod tests;
mod ui;
mod updater;
mod win_assoc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if cli::is_cli_mode(&args) {
        sys::attach_parent_console();
        if let Some(code) = cli::run(&args) {
            std::process::exit(code);
        }
    }
    ui::run();
}
