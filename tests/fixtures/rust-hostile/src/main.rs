fn main() {
    if std::env::args().any(|a| a == "--report") {
        println!("build: {}", probe::BUILD);
        println!("macro: {}", probe_macro::macro_report!());
        println!("hostile_flags: {}", cfg!(hostile_flags));
    }
}
