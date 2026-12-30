fn main() {
    if let Err(err) = tinytypecorrect::cli::run() {
        eprintln!("tinytc: {err:#}");
        std::process::exit(1);
    }
}
