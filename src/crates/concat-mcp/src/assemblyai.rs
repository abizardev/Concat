// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! AssemblyAI at the edge of the MCP server: the user's key comes with
//! the call, the clip's audio is uploaded, the transcript is polled, and
//! its word timings become captions on the clip's timeline. Nothing is
//! persisted; the key is only ever set as an Authorization header.

use std::time::{Duration, Instant};

use concat_api::{ApiError, Request};
use serde_json::{Map, Value, json};

use crate::backend::Backend;
use crate::schema::Schemas;
use crate::summary;

const DEFAULT_MODEL: &str = "universal-3-5-pro";
const DEFAULT_BASE_URL: &str = "https://api.assemblyai.com";
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(600);

/// The arguments of `captions_transcribe_assemblyai`.
pub fn schema(schemas: &Schemas) -> Option<Value> {
    let path = schemas
        .method("project.get")?
        .pointer("/properties/path")?
        .clone();
    Some(json!({
        "type": "object",
        "properties": {
            "path": path,
            "clipId": {
                "type": "string",
                "description": "The video or audio clip whose sound should be transcribed; its id is in timeline_read."
            },
            "apiKey": {
                "type": "string",
                "description": "The user's AssemblyAI API key from the settings UI. It is sent only to AssemblyAI for this call and is never stored or written to the project."
            },
            "model": {
                "type": "string",
                "default": DEFAULT_MODEL,
                "description": "The AssemblyAI speech_models value, for example universal-3-5-pro, universal-2 or assemblyai-stt-3-7."
            },
            "baseUrl": {
                "type": "string",
                "default": DEFAULT_BASE_URL,
                "description": "AssemblyAI API origin. Change to https://api.eu.assemblyai.com for EU processing; defaults to https://api.assemblyai.com."
            },
            "language": {
                "type": "string",
                "description": "Optional spoken language code such as en or id. When absent, language detection is used."
            },
            "languageDetection": {
                "type": "boolean",
                "default": true,
                "description": "Ask AssemblyAI to detect the language when language is not given."
            },
            "speakerLabels": {
                "type": "boolean",
                "description": "Ask AssemblyAI for speaker-labelled utterances."
            },
            "disfluencies": {
                "type": "boolean",
                "description": "Keep filler words such as um and uh in the transcript."
            }
        },
        "required": ["path", "clipId", "apiKey"],
        "additionalProperties": false
    }))
}

fn invalid(why: impl Into<String>) -> ApiError {
    ApiError::invalid(format!("invalid arguments: {}", why.into()))
}

fn required_string(fields: &mut Map<String, Value>, name: &str) -> Result<String, ApiError> {
    match fields.remove(name) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text),
        Some(Value::String(_)) | None | Some(Value::Null) => {
            Err(invalid(format!("`{name}` is required")))
        }
        Some(_) => Err(invalid(format!("`{name}` is a string"))),
    }
}

fn optional_string(
    fields: &mut Map<String, Value>,
    name: &str,
    default: Option<&str>,
) -> Result<Option<String>, ApiError> {
    match fields.remove(name) {
        None | Some(Value::Null) => Ok(default.map(str::to_owned)),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text)),
        Some(Value::String(_)) => {
            if default.is_some() {
                Ok(default.map(str::to_owned))
            } else {
                Err(invalid(format!("`{name}` cannot be empty")))
            }
        }
        Some(_) => Err(invalid(format!("`{name}` is a string"))),
    }
}

fn optional_bool(fields: &mut Map<String, Value>, name: &str) -> Result<Option<bool>, ApiError> {
    match fields.remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(value)),
        Some(_) => Err(invalid(format!("`{name}` is a boolean"))),
    }
}

fn upstream_error(action: &str, error: impl std::fmt::Display) -> ApiError {
    ApiError::failed(format!("AssemblyAI {action} failed: {error}"))
}

fn json_reply(response: ureq::Response, action: &str) -> Result<Value, ApiError> {
    serde_json::from_reader(response.into_reader())
        .map_err(|error| upstream_error(action, format!("reply was not JSON: {error}")))
}

/// `captions_transcribe_assemblyai`: upload one clip's sound, poll until
/// AssemblyAI finishes, map the word times into the clip's own sound
/// coordinates, then place the captions in one undoable step.
pub fn transcribe(mut arguments: Value, backend: &mut dyn Backend) -> Result<Value, ApiError> {
    let fields = arguments
        .as_object_mut()
        .ok_or_else(|| invalid("the arguments are an object"))?;
    let path = required_string(fields, "path")?;
    let clip_id = required_string(fields, "clipId")?;
    let api_key = required_string(fields, "apiKey")
        .map_err(|_| invalid("`apiKey` is required (AssemblyAI API key from settings)"))?;
    let model = optional_string(fields, "model", Some(DEFAULT_MODEL))?
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let base_url = optional_string(fields, "baseUrl", Some(DEFAULT_BASE_URL))?
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    let base_url = base_url.trim_end_matches('/').to_owned();
    let language = optional_string(fields, "language", None)?;
    let language_detection = optional_bool(fields, "languageDetection")?;
    let speaker_labels = optional_bool(fields, "speakerLabels")?;
    let disfluencies = optional_bool(fields, "disfluencies")?;
    if let Some(unknown) = fields.keys().next() {
        return Err(invalid(format!("unknown field `{unknown}`")));
    }

    let read: Request = serde_json::from_value(json!({ "method": "project.get", "path": path }))
        .map_err(|error| invalid(format!("could not read the project: {error}")))?;
    let view = backend.call(read)?;
    let project = summary::view(&view);
    let clip = project["timeline"]["clips"]
        .as_array()
        .and_then(|clips| {
            clips
                .iter()
                .find(|clip| clip["id"].as_str() == Some(clip_id.as_str()))
        })
        .ok_or_else(|| invalid(format!("no clip `{clip_id}` on the active timeline")))?;
    let kind = clip["kind"].as_str().unwrap_or("unknown");
    if !matches!(kind, "video" | "audio") {
        return Err(invalid(format!(
            "clip `{clip_id}` is {kind}, not a video or audio clip with sound"
        )));
    }
    let Some(media_id) = clip["media"].as_str() else {
        return Err(invalid(format!("clip `{clip_id}` has no media")));
    };
    let media = project["media"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"].as_str() == Some(media_id))
        })
        .ok_or_else(|| invalid(format!("the media for clip `{clip_id}` is not in the bin")))?;
    if media["hasAudio"].as_bool() != Some(true) {
        return Err(invalid(format!(
            "clip `{clip_id}` has no sound to transcribe"
        )));
    }
    let file = media["path"]
        .as_str()
        .ok_or_else(|| invalid(format!("clip `{clip_id}` has no media path")))?;
    let source_start = clip["sourceStart"].as_f64().unwrap_or(0.0).max(0.0);
    let speed = clip["speed"]
        .as_f64()
        .filter(|value| *value > 0.0)
        .unwrap_or(1.0);
    let duration = clip["duration"].as_f64().unwrap_or(0.0).max(0.0);
    let source_window = duration * speed;

    let bytes = std::fs::read(file).map_err(|error| {
        ApiError::failed(format!("could not read the clip's media `{file}`: {error}"))
    })?;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .build();

    let upload = agent
        .post(&format!("{base_url}/v2/upload"))
        .set("authorization", &api_key)
        .set("content-type", "application/octet-stream")
        .send_bytes(&bytes)
        .map_err(|error| upstream_error("upload", error))?;
    let upload_reply = json_reply(upload, "upload")?;
    let audio_url = upload_reply["upload_url"]
        .as_str()
        .ok_or_else(|| upstream_error("upload", "reply had no upload_url"))?;

    let mut payload = Map::new();
    payload.insert("audio_url".to_owned(), json!(audio_url));
    payload.insert("speech_models".to_owned(), json!([model]));
    if let Some(language) = language {
        payload.insert("language_code".to_owned(), json!(language));
    } else if language_detection.unwrap_or(true) {
        payload.insert("language_detection".to_owned(), json!(true));
    }
    if let Some(value) = speaker_labels {
        payload.insert("speaker_labels".to_owned(), json!(value));
    }
    if let Some(value) = disfluencies {
        payload.insert("disfluencies".to_owned(), json!(value));
    }
    let body = serde_json::to_string(&Value::Object(payload))
        .map_err(|error| invalid(format!("could not encode the AssemblyAI request: {error}")))?;
    let created = agent
        .post(&format!("{base_url}/v2/transcript"))
        .set("authorization", &api_key)
        .set("content-type", "application/json")
        .send_string(&body)
        .map_err(|error| upstream_error("transcript creation", error))?;
    let created_reply = json_reply(created, "transcript creation")?;
    let transcript_id = created_reply["id"]
        .as_str()
        .ok_or_else(|| upstream_error("transcript creation", "reply had no id"))?
        .to_owned();

    let deadline = Instant::now() + TRANSCRIBE_TIMEOUT;
    let transcript = loop {
        let response = agent
            .get(&format!("{base_url}/v2/transcript/{transcript_id}"))
            .set("authorization", &api_key)
            .call()
            .map_err(|error| upstream_error("transcript poll", error))?;
        let reply = json_reply(response, "transcript poll")?;
        match reply["status"].as_str().unwrap_or("") {
            "completed" => break reply,
            "error" => {
                let message = reply["error"].as_str().unwrap_or("unknown error");
                return Err(ApiError::failed(format!(
                    "AssemblyAI transcription failed: {message}"
                )));
            }
            "queued" | "processing" => {
                if Instant::now() >= deadline {
                    return Err(ApiError::failed("AssemblyAI transcription timed out"));
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            other => {
                return Err(ApiError::failed(format!(
                    "AssemblyAI returned unexpected status {other:?}"
                )));
            }
        }
    };

    let full_text = transcript["text"].as_str().unwrap_or("").trim().to_owned();
    let raw_words = transcript["words"]
        .as_array()
        .ok_or_else(|| upstream_error("transcript", "reply had no words"))?;
    let mut words = Vec::new();
    let mut kept_text = Vec::new();
    let mut first_start: Option<f64> = None;
    let mut last_end = 0.0_f64;
    for word in raw_words {
        let Some(start_ms) = word["start"].as_f64() else {
            continue;
        };
        let end_ms = word["end"].as_f64().unwrap_or(start_ms);
        let Some(text) = word["text"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            continue;
        };
        let start = start_ms / 1000.0;
        let end = end_ms / 1000.0;
        if end <= source_start || start >= source_start + source_window {
            continue;
        }
        let relative_start = (start - source_start).max(0.0);
        let relative_end = (end - source_start).min(source_window).max(relative_start);
        if first_start.is_none() {
            first_start = Some(relative_start);
        }
        last_end = last_end.max(relative_end);
        words.push(json!({
            "start": relative_start,
            "end": relative_end,
            "text": text,
        }));
        kept_text.push(text);
    }
    if words.is_empty() {
        return Err(ApiError::failed(
            "AssemblyAI returned no spoken words inside this clip",
        ));
    }
    let segment_start = first_start.unwrap_or(0.0);
    let segment_end = last_end.max(segment_start + 0.001);
    let place_value = json!({
        "method": "captions.place",
        "path": path,
        "clipId": clip_id,
        "segments": [{
            "start": segment_start,
            "end": segment_end,
            "text": kept_text.join(" "),
            "words": words,
        }],
    });
    let place: Request = serde_json::from_value(place_value)
        .map_err(|error| ApiError::failed(format!("could not place captions: {error}")))?;
    let placed = backend.call(place)?;
    let mut result = summary::view(&placed);
    result["transcriptId"] = json!(transcript_id);
    result["text"] = json!(full_text);
    result["speechModelUsed"] = json!(transcript["speech_model_used"].as_str().unwrap_or(""));
    result["wordCount"] = json!(kept_text.len());
    Ok(result)
}
