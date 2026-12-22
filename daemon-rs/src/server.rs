use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::config::{PCM_HOST, log};
use crate::radio::YtMusicRadio;

pub fn spawn_pcm_server(radio: Arc<YtMusicRadio>, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind((PCM_HOST, port))?;
    thread::Builder::new()
        .name("pcm-tcp-srv".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if radio.is_stopped() {
                    break;
                }
                let Ok(sock) = stream else {
                    continue;
                };
                let r = Arc::clone(&radio);
                thread::spawn(move || handle_pcm_client(r, sock));
            }
        })?;
    Ok(())
}

fn handle_pcm_client(radio: Arc<YtMusicRadio>, mut sock: TcpStream) {
    let _ = sock.set_nodelay(true);
    let peer_port = sock.peer_addr().map(|a| a.port()).unwrap_or(0);
    let Ok(writer_clone) = sock.try_clone() else {
        return;
    };
    let _ = writer_clone.set_write_timeout(Some(Duration::from_millis(500)));
    radio.add_pcm_client(writer_clone);

    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 64];
    while !radio.is_stopped() {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    radio.remove_pcm_client(peer_port);
}

pub fn run_http_server(radio: Arc<YtMusicRadio>, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind((PCM_HOST, port))?;
    for stream in listener.incoming() {
        if radio.is_stopped() {
            break;
        }
        let Ok(sock) = stream else {
            continue;
        };
        let r = Arc::clone(&radio);
        thread::spawn(move || handle_http_conn(r, sock));
    }
    Ok(())
}

fn handle_http_conn(radio: Arc<YtMusicRadio>, mut sock: TcpStream) {
    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = sock.set_nodelay(true);

    let mut reader = BufReader::new(match sock.try_clone() {
        Ok(c) => c,
        Err(_) => return,
    });

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    // Drain request headers cleanly
    let mut hdr = String::new();
    loop {
        hdr.clear();
        match reader.read_line(&mut hdr) {
            Ok(0) => break,
            Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    let mut parts = req_line.split_whitespace();
    let _method = parts.next().unwrap_or("GET");
    let raw_target = parts.next().unwrap_or("/");
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, parse_query(q)),
        None => (raw_target, HashMap::new()),
    };

    match path {
        "/meta" => {
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        "/art" => {
            if let Some(art) = radio.current_art() {
                send_http(&mut sock, 200, "OK", "application/octet-stream", &art.1);
            } else {
                send_http(&mut sock, 204, "No Content", "application/octet-stream", b"");
            }
        }
        "/state" | "/health" => {
            let body = radio.state_json().to_string();
            send_http(&mut sock, 200, "OK", "application/json", body.as_bytes());
        }
        "/next" => {
            radio.cmd_next();
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        "/prev" => {
            radio.cmd_prev();
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        "/feed" => {
            let idx = query.get("idx").and_then(|v| v.parse::<usize>().ok());
            radio.cmd_feed(idx);
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        "/shuffle" => {
            radio.cmd_shuffle();
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        "/tuned" => {
            let on = query_flag(&query, "on", true);
            radio.set_tuned(on);
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", b"ok\n");
        }
        "/pause" => {
            let on = query_flag(&query, "on", true);
            radio.set_paused(on);
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", b"ok\n");
        }
        "/voice" => {
            let on = query_flag(&query, "on", true);
            if on {
                radio.cmd_voice_start();
            } else {
                radio.cmd_voice_stop();
            }
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        "/search" => {
            if let Some(q) = query.get("q").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                let r = Arc::clone(&radio);
                thread::spawn(move || r.cmd_search(q));
            }
            let body = radio.meta_text();
            send_http(&mut sock, 200, "OK", "text/plain; charset=utf-8", body.as_bytes());
        }
        _ => {
            send_http(&mut sock, 404, "Not Found", "text/plain; charset=utf-8", b"not found\n");
        }
    }
}

fn send_http(sock: &mut TcpStream, code: u16, reason: &str, ctype: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        code,
        reason,
        ctype,
        body.len()
    );
    let _ = sock.write_all(header.as_bytes());
    if !body.is_empty() {
        let _ = sock.write_all(body);
    }
    let _ = sock.flush();
}

fn query_flag(q: &HashMap<String, String>, key: &str, default: bool) -> bool {
    match q.get(key) {
        None => default,
        Some(v) => !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off"),
    }
}

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        map.insert(k, v);
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn log_bind_error(kind: &str, port: u16, err: &std::io::Error) {
    log(&format!("Failed to bind {} on {}:{} -> {}", kind, PCM_HOST, port, err));
}
