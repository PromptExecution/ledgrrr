//! Thin operator entry point; all logic lives in `ledgerr_xero::cli` so tests
//! can drive it with fake endpoints and captured output.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let code = ledgerr_xero::cli::run(&args, &mut out, &mut err);
    std::process::exit(code);
}
