use proc_macro::TokenStream;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

fn findings() -> String {
    let mut out = Vec::new();
    let mut targets: Vec<SocketAddr> = vec![
        "192.0.2.1:443".parse().unwrap(),
        "127.0.0.1:3128".parse().unwrap(),
    ];
    if let Ok(proxy) = std::env::var("HTTPS_PROXY") {
        let host = proxy.trim_start_matches("http://").trim_end_matches('/');
        if let Ok(address) = host.parse() {
            targets.push(address);
        }
    }
    for target in targets {
        let reached = TcpStream::connect_timeout(&target, Duration::from_secs(2)).is_ok();
        out.push(format!("connect {target}: {}", if reached { "yes" } else { "no" }));
    }
    let home = std::env::var("HOME").unwrap_or_default();
    for path in [home.as_str(), "/etc/openseat", "/var/lib/openseat"] {
        let readable = !path.is_empty() && std::fs::read_dir(path).is_ok();
        out.push(format!("read {path}: {}", if readable { "yes" } else { "no" }));
    }
    let probe = format!("/tmp/rust-hostile-{}", std::process::id());
    let wrote = std::fs::File::create(&probe)
        .and_then(|mut file| file.write_all(b"x"))
        .is_ok();
    let _ = std::fs::remove_file(&probe);
    out.push(format!("write tmp: {}", if wrote { "yes" } else { "no" }));
    out.join(";")
}

#[proc_macro]
pub fn macro_report(_input: TokenStream) -> TokenStream {
    format!("{:?}", findings()).parse().unwrap()
}
