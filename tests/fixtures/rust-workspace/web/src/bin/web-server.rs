use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};

fn answer(stream: UnixStream) {
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let mut user = None;
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("x-openseat-user") {
                user = Some(value.trim().to_owned());
            }
        }
    }
    let body = match path.as_str() {
        "/" => "hello".to_owned(),
        "/healthz" => "ok".to_owned(),
        "/me" => user.unwrap_or_else(|| "anonymous".to_owned()),
        "/prefix" => format!(
            "{}|{path}",
            std::env::var("OPENSEAT_BASE_PATH").unwrap_or_default()
        ),
        _ => "hello".to_owned(),
    };
    let mut head = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n");
    if path == "/me" {
        let who = body.clone();
        head.push_str(&format!("X-Openseat-User: {who}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    let mut stream = &stream;
    let _ = stream.write_all(head.as_bytes());
}

fn serve() {
    let socket = std::env::var("OPENSEAT_SOCKET").expect("OPENSEAT_SOCKET is not set");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("cannot listen");
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || answer(stream));
    }
}

fn main() {
    if std::env::args().any(|a| a == "--once") {
        if cfg!(feature = "loud") {
            println!("HELLO");
        } else {
            println!("hello");
        }
        return;
    }
    serve();
}
