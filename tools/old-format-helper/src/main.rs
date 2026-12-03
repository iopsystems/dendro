//! `old-format-helper <version> <command> ...`: drives a released dendro
//! build from a separate process. See README.md.

mod v071 {
    use dendro071 as dendro;
    include!("common.rs");
}
mod v083 {
    use dendro083 as dendro;
    include!("common.rs");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((v, rest)) if v == "083" => v083::run(rest),
        Some((v, rest)) if v == "071" => v071::run(rest),
        _ => Err("usage: old-format-helper <083|071> <command> ... (see README.md)".to_string()),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
