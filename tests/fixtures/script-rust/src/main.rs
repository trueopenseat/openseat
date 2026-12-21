fn main() {
    let region = std::env::var("OPENSEAT_PARAM_region").unwrap_or_else(|_| "north".to_owned());
    println!("report for {region}");
}
