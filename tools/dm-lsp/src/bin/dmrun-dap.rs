use std::io::{self, BufReader, BufWriter};

use dmrun_lsp::dap::DapServer;

fn main() {
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                eprintln!(
                    "Usage: dmrun-dap [--version]\nSpeaks Debug Adapter Protocol (DAP) over Content-Length framed stdio."
                );
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("dmrun-dap {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => {
                eprintln!("dmrun-dap: unexpected argument {other:?} (try --help)");
                std::process::exit(2);
            }
        }
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout);

    let mut server = DapServer::new(writer);
    if let Err(err) = server.run(&mut reader) {
        eprintln!("dmrun-dap error: {err:#}");
        std::process::exit(1);
    }
}
