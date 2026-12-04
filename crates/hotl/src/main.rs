fn main() {
    std::process::exit(hotl::run(std::env::args().skip(1).collect()));
}
