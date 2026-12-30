//! The process that `WasmHost` starts for one Lens call.
fn main() {
    if std::env::args_os().skip(1).collect::<Vec<_>>() != ["--wasm-v1"] {
        std::process::exit(64);
    }
    if let Err(error) =
        layrs_weave::wasm_host::serve(std::io::stdin().lock(), std::io::stdout().lock())
    {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
