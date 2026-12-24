//! Host-side IDL extraction. The compile server runs this helper under the
//! same isolation as `cargo-build-sbf`, so the helper's `cargo build` does not
//! execute user code inside the server process.

use std::env;
use std::path::PathBuf;
use std::process;

fn main() {
    let path = match env::args().nth(1) {
        Some(path) => PathBuf::from(path),
        None => {
            eprintln!("usage: arch-idl <program-dir>");
            process::exit(2);
        }
    };

    match arch_satellite_lang_idl::build::IdlBuilder::new()
        .program_path(path)
        .skip_lint(true)
        .no_docs(false)
        .build()
    {
        Ok(idl) => match serde_json::to_string(&idl) {
            Ok(json) => {
                println!("{json}");
            }
            Err(err) => {
                eprintln!("IDL serialize failed: {err}");
                process::exit(1);
            }
        },
        Err(err) => {
            eprintln!("{err}");
            process::exit(1);
        }
    }
}
