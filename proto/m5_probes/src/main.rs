mod deflate_core;
mod m5_1;
mod m5_2;
mod m5_4;
mod m5_5;
mod zip_mini;

use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: m5_probes <m5_1|m5_2|m5_4|m5_5_hardkill> [args...]");
        std::process::exit(2);
    }
    let res = match args[0].as_str() {
        "m5_1" => {
            let dir = args.get(1).map(String::as_str).unwrap_or("bench/corpora");
            m5_1::run(Path::new(dir))
        }
        "m5_2" => {
            let dir = args.get(1).map(String::as_str).unwrap_or("bench/corpora");
            m5_2::run(Path::new(dir))
        }
        "m5_4" => {
            let dir = args.get(1).map(String::as_str).unwrap_or("bench/corpora");
            m5_4::run(Path::new(dir))
        }
        "m5_5_hardkill" => m5_5::run(&args[1..]),
        other => Err(format!("unknown subcommand: {other}")),
    };
    match res {
        Ok(json) => {
            println!("{json}");
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
