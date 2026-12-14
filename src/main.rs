fn main() {
    let cmd = hatbot::cli::try_parse_from(std::env::args_os()).unwrap_or_else(|e| e.exit());
    println!("{cmd:?}");
}
