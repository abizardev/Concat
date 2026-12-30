// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! AutoEdit BYOK settings panel: a tiny localhost HTTP server that serves
//! the settings page and proxies OpenAI-compatible `GET {baseUrl}/models`
//! calls. The API key arrives per request from the settings UI and is
//! never stored, logged, or written to disk.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const MAX_BODY: usize = 1024 * 1024;

struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpResponse {
    fn html(body: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    fn json(status: u16, value: Value) -> HttpResponse {
        HttpResponse {
            status,
            content_type: "application/json; charset=utf-8",
            body: value.to_string().into_bytes(),
        }
    }

    fn error(status: u16, code: &str, message: impl Into<String>) -> HttpResponse {
        HttpResponse::json(
            status,
            json!({ "error": { "code": code, "message": message.into() } }),
        )
    }
}

fn main() {
    let mut port: u16 = 8765;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                let Some(value) = args.next() else {
                    eprintln!("concat-panel: --port needs a number");
                    std::process::exit(2);
                };
                match value.parse() {
                    Ok(value) => port = value,
                    Err(_) => {
                        eprintln!("concat-panel: invalid port {value:?}");
                        std::process::exit(2);
                    }
                }
            }
            "--help" | "-h" => {
                println!("usage: concat-panel [--port PORT]");
                return;
            }
            other => {
                eprintln!("concat-panel: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|error| {
        eprintln!("concat-panel: could not listen on 127.0.0.1:{port}: {error}");
        std::process::exit(1);
    });
    let address = listener.local_addr().expect("a bound address");
    println!("listening on http://{address}");
    let _ = std::io::stdout().flush();
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                thread::spawn(move || {
                    let _ = handle(stream);
                });
            }
            Err(_) => continue,
        }
    }
}

fn handle(mut stream: TcpStream) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let path = target.split('?').next().unwrap_or("").to_owned();
    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let response = if content_length > MAX_BODY {
        HttpResponse::error(413, "body_too_large", "request body is too large")
    } else {
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }
        route(&method, &path, &body)
    };
    write_response(&mut stream, &response)?;
    let _ = stream.flush();
    Ok(())
}

fn route(method: &str, path: &str, body: &[u8]) -> HttpResponse {
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => HttpResponse::html(INDEX_HTML),
        ("GET", "/api/health") => HttpResponse::json(200, json!({ "ok": true })),
        ("POST", "/api/models") => handle_models(body),
        (_, "/") | (_, "/index.html") | (_, "/api/health") | (_, "/api/models") => {
            HttpResponse::error(405, "method_not_allowed", "method not allowed")
        }
        _ => HttpResponse::error(404, "not_found", "not found"),
    }
}

fn handle_models(body: &[u8]) -> HttpResponse {
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return HttpResponse::error(400, "invalid_request", "request body must be a JSON object");
    };
    let base_url = fields
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let api_key = fields.get("apiKey").and_then(Value::as_str).unwrap_or("");
    if base_url.is_empty() || api_key.is_empty() {
        return HttpResponse::error(
            400,
            "invalid_request",
            "`baseUrl` and `apiKey` are required",
        );
    }
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return HttpResponse::error(
            400,
            "invalid_request",
            "`baseUrl` must start with http:// or https://",
        );
    }
    let trimmed = base_url.trim_end_matches('/');
    let url = if trimmed.ends_with("/models") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/models")
    };
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .build();
    let result = agent
        .get(&url)
        .set("authorization", &format!("Bearer {api_key}"))
        .set("accept", "application/json")
        .call();
    match result {
        Ok(response) => {
            let text = response.into_string().unwrap_or_default();
            match serde_json::from_str::<Value>(&text) {
                Ok(value) => match extract_models(&value) {
                    Some(models) => HttpResponse::json(200, json!({ "models": models })),
                    None => HttpResponse::error(
                        502,
                        "provider_error",
                        "Provider reply had no model list (expected data[].id)",
                    ),
                },
                Err(_) => {
                    HttpResponse::error(502, "provider_error", "Provider reply was not valid JSON")
                }
            }
        }
        Err(ureq::Error::Status(code, response)) => {
            let text = response.into_string().unwrap_or_default();
            let detail = provider_error_message(&text)
                .unwrap_or_else(|| "provider refused the request".to_owned());
            let message = redact(&format!("HTTP {code}: {detail}"), api_key);
            HttpResponse::error(502, "provider_error", message)
        }
        Err(ureq::Error::Transport(error)) => {
            let message = redact(&format!("Could not reach provider: {error}"), api_key);
            HttpResponse::error(502, "provider_unreachable", message)
        }
    }
}

fn extract_models(value: &Value) -> Option<Vec<String>> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))?;
    let mut models: Vec<String> = Vec::new();
    for item in items {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("name").and_then(Value::as_str))
            .or_else(|| item.as_str());
        if let Some(id) = id {
            let id = id.trim();
            if !id.is_empty() && !models.iter().any(|existing| existing == id) {
                models.push(id.to_owned());
            }
        }
    }
    Some(models)
}

fn provider_error_message(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .map(str::to_owned)
}

fn redact(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        message.to_owned()
    } else {
        message.replace(secret, "[redacted]")
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        _ => "Response",
    }
}

fn write_response(stream: &mut TcpStream, response: &HttpResponse) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len()
    )?;
    stream.write_all(&response.body)
}
