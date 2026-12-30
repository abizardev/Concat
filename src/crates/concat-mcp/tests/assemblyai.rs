// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! AssemblyAI transcription through the MCP server: a fake AssemblyAI
//! HTTP boundary at the system edge, a real Concat project, and the
//! captions that land on its timeline.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

struct Agent {
    child: Child,
    input: ChildStdin,
    lines: mpsc::Receiver<Value>,
    next: i64,
}

impl Agent {
    fn spawn(home: &Path) -> Agent {
        let mut command = Command::new(env!("CARGO_BIN_EXE_concat-mcp"));
        command
            .arg("headless")
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("APPDATA", home.join("AppData"))
            .env("LOCALAPPDATA", home.join("LocalAppData"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env_remove("ASSEMBLYAI_API_KEY")
            .env_remove("ASSEMBLYAI_BASE_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().expect("the MCP server starts");
        let input = child.stdin.take().expect("stdin");
        let output: ChildStdout = child.stdout.take().expect("stdout");
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { return };
                let value: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("stdout carries only JSON-RPC: {line:?}"));
                if send.send(value).is_err() {
                    return;
                }
            }
        });
        Agent {
            child,
            input,
            lines,
            next: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.input, "{message}").expect("writes");
        self.input.flush().expect("flushes");
    }

    fn line(&self) -> Value {
        self.lines
            .recv_timeout(Duration::from_secs(120))
            .expect("the server answers")
    }

    fn ask(&mut self, method: &str, params: Value) -> (Vec<Value>, Value) {
        let id = self.next;
        self.next += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut notes = Vec::new();
        loop {
            let line = self.line();
            if line.get("id") == Some(&json!(id)) {
                return (notes, line);
            }
            notes.push(line);
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let (_, reply) = self.ask(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = reply
            .get("result")
            .unwrap_or_else(|| panic!("{name}: {reply}"))
            .clone();
        assert_eq!(result["isError"], false, "{name}: {result}");
        result
    }

    fn tool_error(&mut self, name: &str, arguments: Value) -> Value {
        let (_, reply) = self.ask(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = reply
            .get("result")
            .unwrap_or_else(|| panic!("{name}: {reply}"))
            .clone();
        assert_eq!(result["isError"], true, "{name}: {result}");
        result
    }

    fn end(mut self) {
        drop(self.input);
        for _ in 0..200 {
            if let Ok(Some(status)) = self.child.try_wait() {
                assert!(status.success(), "{status}");
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        panic!("the server did not exit when its input closed");
    }
}

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A tiny AssemblyAI stand-in on a loopback port: raw audio upload,
/// transcript creation and one completed poll. It records what the
/// server sent so the test can check the boundary contract.
struct FakeAssemblyAi {
    address: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<Mutex<bool>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeAssemblyAi {
    fn start() -> FakeAssemblyAi {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        listener.set_nonblocking(true).expect("nonblocking accept");
        let address = listener.local_addr().expect("an address").to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(Mutex::new(false));
        let thread_seen = Arc::clone(&seen);
        let thread_stop = Arc::clone(&stop);
        let thread_address = address.clone();
        let thread = thread::spawn(move || {
            while !*thread_stop.lock().expect("unpoisoned") {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let seen = Arc::clone(&thread_seen);
                        let address = thread_address.clone();
                        thread::spawn(move || serve_one(&mut stream, &address, seen));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        FakeAssemblyAi {
            address,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("unpoisoned").clone()
    }
}

impl Drop for FakeAssemblyAi {
    fn drop(&mut self) {
        *self.stop.lock().expect("unpoisoned") = true;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_one(stream: &mut std::net::TcpStream, address: &str, seen: Arc<Mutex<Vec<Seen>>>) {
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
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    if length > 0 {
        let _ = reader.read_exact(&mut body);
    }
    seen.lock().expect("unpoisoned").push(Seen {
        method: method.clone(),
        path: path.clone(),
        headers,
        body,
    });
    let response = match (method.as_str(), path.as_str()) {
        ("POST", "/v2/upload") => {
            json!({ "upload_url": format!("http://{address}/audio.wav") })
        }
        ("POST", "/v2/transcript") => json!({ "id": "tr_test" }),
        ("GET", "/v2/transcript/tr_test") => json!({
            "id": "tr_test",
            "status": "completed",
            "speech_model_used": "universal-3-5-pro",
            "text": "Hello world",
            "words": [
                { "text": "Hello", "start": 1000, "end": 1500 },
                { "text": "world", "start": 1600, "end": 2100 }
            ]
        }),
        _ => json!({ "error": "not found" }),
    };
    let payload = response.to_string();
    let status = if path == "/nope" {
        "404 Not Found"
    } else {
        "200 OK"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.flush();
}

/// Three seconds of silence in a small PCM WAV, written with the same
/// bytes on every platform.
fn write_wav(path: &Path) {
    let sample_rate = 8_000u32;
    let seconds = 3u32;
    let data_len = sample_rate * seconds * 2;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, 0);
    std::fs::write(path, wav).expect("write the WAV");
}

fn inside_project(path: &Path) -> String {
    let mut found = String::new();
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let nested = inside_project(&p);
                if nested.contains("test-key") {
                    found = nested;
                }
            } else if let Ok(text) = std::fs::read_to_string(&p)
                && text.contains("test-key")
            {
                found = p.to_string_lossy().into_owned();
            }
        }
    }
    found
}

#[test]
fn an_assemblyai_key_from_the_settings_transcribes_a_clip_into_timeline_captions() {
    let scratch = tempfile::tempdir().expect("scratch");
    let home = scratch.path();
    let fake = FakeAssemblyAi::start();
    let wav = home.join("voice.wav");
    write_wav(&wav);

    let mut agent = Agent::spawn(home);
    let (_, welcome) = agent.ask(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "assemblyai-e2e", "version": "1" },
        }),
    );
    assert!(welcome["result"]["capabilities"]["tools"].is_object());
    agent.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let (_, listed) = agent.ask("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().expect("tools");
    let tool = tools
        .iter()
        .find(|tool| tool["name"] == "captions_transcribe_assemblyai")
        .expect("the AssemblyAI tool is listed");
    assert_eq!(tool["inputSchema"]["type"], "object");
    let required = tool["inputSchema"]["required"]
        .as_array()
        .expect("required fields");
    for field in ["path", "clipId", "apiKey"] {
        assert!(
            required.iter().any(|value| value == field),
            "{field} must be required"
        );
    }

    let created = agent.tool(
        "project_create",
        json!({
            "location": home.to_string_lossy(),
            "name": "Assembly Cut",
            "video": { "width": 320, "height": 180, "rateNum": 30, "rateDen": 1 },
        }),
    );
    let project = home.join("Assembly Cut");
    let path = project.to_string_lossy().into_owned();
    assert_eq!(
        created["structuredContent"]["project"]["name"],
        "Assembly Cut"
    );

    let read = agent.tool("timeline_read", json!({ "path": path }));
    let track = read["structuredContent"]["timeline"]["tracks"][0]["id"]
        .as_str()
        .expect("a track")
        .to_owned();
    let imported = agent.tool(
        "media_import",
        json!({ "path": path, "file": wav.to_string_lossy() }),
    );
    let media = imported["structuredContent"]["createdId"]
        .as_str()
        .expect("media id")
        .to_owned();
    let placed = agent.tool(
        "clip_add",
        json!({ "path": path, "mediaId": media, "trackId": track, "start": 0.0 }),
    );
    let clip = placed["structuredContent"]["createdId"]
        .as_str()
        .expect("clip id")
        .to_owned();

    // No key from settings: a tool error, nothing sent, no caption added.
    let refused = agent.tool_error(
        "captions_transcribe_assemblyai",
        json!({ "path": path, "clipId": clip, "baseUrl": fake.base_url() }),
    );
    let refused_text = refused["content"][0]["text"].as_str().unwrap_or("");
    assert!(refused_text.contains("apiKey"), "{refused}");
    assert!(fake.seen().is_empty(), "no request without an API key");

    let transcribed = agent.tool(
        "captions_transcribe_assemblyai",
        json!({
            "path": path,
            "clipId": clip,
            "apiKey": "test-key",
            "model": "universal-3-5-pro",
            "baseUrl": fake.base_url(),
        }),
    );
    assert_eq!(transcribed["structuredContent"]["transcriptId"], "tr_test");
    assert_eq!(transcribed["structuredContent"]["text"], "Hello world");
    assert_eq!(
        transcribed["structuredContent"]["speechModelUsed"],
        "universal-3-5-pro"
    );

    let seen = fake.seen();
    assert_eq!(seen.len(), 3, "upload, create and one poll: {seen:?}");
    let upload = seen
        .iter()
        .find(|request| request.method == "POST" && request.path == "/v2/upload")
        .expect("upload request");
    assert_eq!(upload.header("authorization"), Some("test-key"));
    assert_eq!(upload.body, std::fs::read(&wav).expect("the WAV"));
    let create = seen
        .iter()
        .find(|request| request.method == "POST" && request.path == "/v2/transcript")
        .expect("transcript request");
    let sent: Value = serde_json::from_slice(&create.body).expect("JSON body");
    assert_eq!(sent["speech_models"], json!(["universal-3-5-pro"]));
    assert_eq!(sent["audio_url"], format!("{}/audio.wav", fake.base_url()));
    let poll = seen
        .iter()
        .find(|request| request.method == "GET" && request.path == "/v2/transcript/tr_test")
        .expect("poll request");
    assert_eq!(poll.header("authorization"), Some("test-key"));

    let after = agent.tool("timeline_read", json!({ "path": path }));
    let captions: Vec<&Value> = after["structuredContent"]["timeline"]["clips"]
        .as_array()
        .expect("clips")
        .iter()
        .filter(|clip| clip["kind"] == "text")
        .collect();
    assert_eq!(captions.len(), 1, "{after}");
    assert_eq!(captions[0]["text"], "Hello world");
    let start = captions[0]["start"].as_f64().expect("start");
    assert!(
        (start - 1.0).abs() < 0.05,
        "starts where Hello was said: {start}"
    );
    let duration = captions[0]["duration"].as_f64().expect("duration");
    assert!(duration >= 1.0, "covers the spoken words: {duration}");

    // The API key came from settings for this call and was not written
    // into the project folder.
    assert_eq!(
        inside_project(&project),
        "",
        "key persisted under the project"
    );
    agent.end();
}
