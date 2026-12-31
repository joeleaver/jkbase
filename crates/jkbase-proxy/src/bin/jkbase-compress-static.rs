//! The compressing child on its own, for tests and for timing it by hand. The server runs it as
//! `jkbase-server compress-static`.

fn main() {
    std::process::exit(jkbase_proxy::edge::compress_child(std::env::args().skip(1)));
}
