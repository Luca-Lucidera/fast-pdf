//! pdfrs — a native PDF viewer whose whole PDF stack is written from scratch on `std`.

mod app_state;
mod cli;
mod engine;
mod gfx;
mod pdf;
mod png;
mod sign;
mod sign_font;
mod split;
mod sys;
mod tab;
#[cfg(test)]
mod tests;
mod ui;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = cli::run(&args) {
        std::process::exit(code);
    }
    ui::run();
}
