//! `awaito-engined`: the Awaito engine as a long-lived daemon. Everything lives in
//! `awaito_engine::daemon`; run with `--help` for the flags.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(awaito_engine::daemon::main(&args));
}
