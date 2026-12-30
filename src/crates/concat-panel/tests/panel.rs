// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The local AutoEdit settings panel: its HTTP boundary to an
//! OpenAI-compatible provider and the settings UI it serves.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

struct Panel {
    child: Child,
    base: String,
}

impl Panel {
    fn spawn() -> Panel {
        let mut child = Command::new(env!("CARGO_BIN_EXE_concat-panel"))
            .arg("--port")
            .arg("0")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("panel starts");
        let stdout = child.stdout.take().expect("stdout");
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        let line = lines
            .recv_timeout(Duration::from_secs(30))
            .expect("panel prints its address");
        let base = line
            .trim()
            .strip_prefix("listening on ")
            .unwrap_or_else(|| panic!("unexpected startup line: {line:?}"))
            .to_owned();
        Panel { child, base }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct FakeProvider {
    base: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<Mutex<bool>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeProvider {
    fn start() -> FakeProvider {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(Mutex::new(false));
        let thread_seen = Arc::clone(&seen);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !*thread_stop.lock().expect("unpoisoned") {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let seen = Arc::clone(&thread_seen);
                        thread::spawn(move || serve_provider(&mut stream, seen));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        FakeProvider {
            base,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn seen(&self) -> Vec<(String, String)> {
        self.seen.lock().expect("unpoisoned").clone()
    }
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        *self.stop.lock().expect("unpoisoned") = true;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_provider(stream: &mut std::net::TcpStream, seen: Arc<Mutex<Vec<(String, String)>>>) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut auth = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("authorization")
        {
            auth = value.trim().to_owned();
        }
    }
    seen.lock()
        .expect("unpoisoned")
        .push((format!("{method} {path}"), auth.clone()));
    let (status, body) = if method == "GET" && path == "/v1/models" && auth == "Bearer good-key" {
        (
            "200 OK",
            json!({ "object": "list", "data": [
                { "id": "model-b", "object": "model" },
                { "id": "model-a", "object": "model" },
                { "id": "model-b", "object": "model" }
            ]})
            .to_string(),
        )
    } else if method == "GET" && path == "/v1/models" {
        (
            "401 Unauthorized",
            json!({ "error": { "message": "invalid api key" } }).to_string(),
        )
    } else {
        (
            "404 Not Found",
            json!({ "error": { "message": "nope" } }).to_string(),
        )
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.flush();
    let _ = reader.read(&mut []);
}

fn post_json(url: &str, body: &Value) -> (u16, Value) {
    let response = ureq::post(url)
        .set("content-type", "application/json")
        .send_string(&body.to_string());
    let (status, response) = match response {
        Ok(response) => (response.status(), response),
        Err(ureq::Error::Status(status, response)) => (status, response),
        Err(error) => panic!("request failed: {error}"),
    };
    let parsed: Value = serde_json::from_reader(response.into_reader()).expect("JSON");
    (status, parsed)
}

fn get_text(url: &str) -> (u16, String) {
    let response = ureq::get(url).call().expect("GET");
    (response.status(), response.into_string().expect("text"))
}

#[test]
fn testing_a_model_fetches_the_provider_model_list_and_the_ui_has_the_byok_fields() {
    let provider = FakeProvider::start();
    let panel = Panel::spawn();

    let (status, html) = get_text(&panel.url("/"));
    assert_eq!(status, 200);
    for marker in [
        "id=\"baseUrl\"",
        "id=\"apiKey\"",
        "id=\"testModels\"",
        "id=\"modelId\"",
        "id=\"saveSettings\"",
        "Base URL",
        "API key",
        "Model ID",
        "Test Model",
        "Save Settings",
    ] {
        assert!(html.contains(marker), "the panel HTML lacks {marker}");
    }

    let (status, reply) = post_json(
        &panel.url("/api/models"),
        &json!({ "baseUrl": format!("{}/v1", provider.base), "apiKey": "good-key" }),
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["models"], json!(["model-b", "model-a"]));
    let seen = provider.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, "GET /v1/models");
    assert_eq!(seen[0].1, "Bearer good-key");
}

#[test]
fn missing_inputs_are_refused_before_calling_a_provider() {
    let provider = FakeProvider::start();
    let panel = Panel::spawn();
    let (status, reply) = post_json(&panel.url("/api/models"), &json!({ "baseUrl": "" }));
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("apiKey") || message.contains("baseUrl")),
        "{reply}"
    );
    assert!(provider.seen().is_empty());
}

#[test]
fn a_provider_error_is_reported_without_echoing_the_key() {
    let provider = FakeProvider::start();
    let panel = Panel::spawn();
    let (status, reply) = post_json(
        &panel.url("/api/models"),
        &json!({ "baseUrl": format!("{}/v1", provider.base), "apiKey": "secret-wrong-key" }),
    );
    assert_eq!(status, 502, "{reply}");
    let message = reply["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("401") || message.to_lowercase().contains("unauthorized"),
        "{reply}"
    );
    assert!(
        !message.contains("secret-wrong-key"),
        "the key leaked into the error: {reply}"
    );
    assert_eq!(provider.seen()[0].1, "Bearer secret-wrong-key");
}
