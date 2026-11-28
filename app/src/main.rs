// В выпускной сборке без чёрного окна консоли
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Err(e) = gydm::run(gydm::RunOptions::default()) {
        eprintln!("Окно не запустилось: {e}");
        std::process::exit(1);
    }
}
