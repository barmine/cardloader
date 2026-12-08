//! A vision language model on the user's own server, asked over the OpenAI-compatible chat API that llama-server,
//! LM Studio, vLLM and Ollama all serve: for a model too large for this computer (`catalog::ModelSpec::remote`).
//! The questions and grammars are the ones every local model gets; the server applies the model's chat template.

use std::time::Duration;

use serde_json::{json, Value};

use super::VisionModel;
use crate::error::{Error, Result};
use crate::imaging;

/// A large model on a busy server can take a while over a card with its back.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);

/// Where the server is (`settings.remote_server`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Endpoint {
    /// The server's address as the user wrote it: `http://host:8080`, `…/v1` or the full `…/v1/chat/completions`.
    pub url: String,
    /// The model's name on the server; servers that hold one model (llama-server) ignore it.
    pub model: String,
}

impl Endpoint {
    pub fn is_set(&self) -> bool {
        !self.url.trim().is_empty()
    }

    /// The chat completions URL, from however much of it the user wrote.
    pub fn chat_url(&self) -> String {
        let url = self.url.trim().trim_end_matches('/');
        if url.ends_with("/chat/completions") {
            url.to_string()
        } else if url.ends_with("/v1") {
            format!("{url}/chat/completions")
        } else {
            format!("{url}/v1/chat/completions")
        }
    }

    /// The server as people know it: its host and port.
    pub fn host(&self) -> String {
        let url = self.url.trim();
        let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
        rest.split('/').next().unwrap_or(rest).to_string()
    }
}

pub struct RemoteVision {
    http: reqwest::Client,
    endpoint: Endpoint,
    /// The catalog's name for the model, sent when the settings name none.
    default_model: &'static str,
}

impl RemoteVision {
    pub fn new(http: reqwest::Client, endpoint: Endpoint, default_model: &'static str) -> Self {
        RemoteVision {
            http,
            endpoint,
            default_model,
        }
    }

    /// The request: the pictures (JPEGs) before the question, as the app's own models get them.
    fn body(
        &self,
        images: &[&[u8]],
        prompt: &str,
        grammar: Option<&str>,
        max_tokens: u32,
    ) -> Value {
        let mut content: Vec<Value> = images
            .iter()
            .map(|jpeg| {
                json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:image/jpeg;base64,{}", imaging::b64(jpeg)) },
                })
            })
            .collect();
        content.push(json!({ "type": "text", "text": prompt }));
        let model = match self.endpoint.model.trim() {
            "" => self.default_model,
            m => m,
        };
        // Near-greedy, as in the app (`llama::LlamaVision`): the answer is read off the card.
        let mut body = json!({
            "model": model,
            "messages": [{ "role": "user", "content": content }],
            "max_tokens": max_tokens,
            "temperature": 0.1,
            "min_p": 0.15,
            "repeat_penalty": 1.05,
            "stream": false,
            // Qwen3.x thinks before answering unless its template is told not to; other models ignore it.
            "chat_template_kwargs": { "enable_thinking": false },
        });
        // llama-server holds the answer to the grammar as the app does; servers that don't know the field ignore
        // it, and the answer's JSON is found in whatever surrounds it.
        if let Some(g) = grammar {
            body["grammar"] = json!(g);
        }
        body
    }
}

/// The answer's text, without a thought a server left in it.
fn answer_of(response: &Value) -> Result<String> {
    let text = response["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| Error::msg(format!("the server gave no answer: {response}")))?;
    let text = match text.find("</think>") {
        Some(end) => &text[end + "</think>".len()..],
        None => text,
    };
    Ok(text.trim().to_string())
}

impl VisionModel for RemoteVision {
    // Called off the async threads (`spawn_blocking`), as llama.cpp is: the request waits on the app's runtime.
    fn generate(
        &self,
        images: &[&[u8]],
        prompt: &str,
        grammar: Option<&str>,
        max_tokens: u32,
    ) -> Result<String> {
        let url = self.endpoint.chat_url();
        let body = self.body(images, prompt, grammar, max_tokens);
        let host = self.endpoint.host();
        tokio::runtime::Handle::current().block_on(async {
            let response = self
                .http
                .post(&url)
                .timeout(ANSWER_TIMEOUT)
                .json(&body)
                .send()
                .await
                .map_err(|e| Error::msg(format!("cannot reach the model server {host}: {e}")))?;
            let status = response.status();
            let text = response
                .text()
                .await
                .map_err(|e| Error::msg(format!("the model server {host} broke off: {e}")))?;
            if !status.is_success() {
                let text: String = text.chars().take(500).collect();
                return Err(Error::msg(format!(
                    "the model server {host} answered {status}: {text}"
                )));
            }
            let response: Value = serde_json::from_str(&text).map_err(|_| {
                Error::msg(format!(
                    "the model server {host} didn't answer as an OpenAI-compatible API"
                ))
            })?;
            answer_of(&response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(url: &str) -> Endpoint {
        Endpoint {
            url: url.into(),
            model: String::new(),
        }
    }

    #[test]
    fn finds_the_chat_url() {
        for url in [
            "http://10.0.0.5:8080",
            "http://10.0.0.5:8080/",
            "http://10.0.0.5:8080/v1",
            " http://10.0.0.5:8080/v1/chat/completions ",
        ] {
            assert_eq!(
                endpoint(url).chat_url(),
                "http://10.0.0.5:8080/v1/chat/completions",
                "{url}"
            );
        }
        assert_eq!(endpoint("http://10.0.0.5:8080/v1").host(), "10.0.0.5:8080");
        assert!(!endpoint("  ").is_set());
    }

    #[test]
    fn asks_with_the_pictures_first() {
        let remote = RemoteVision::new(
            reqwest::Client::new(),
            endpoint("http://x"),
            "Qwen3.8-Flash-Next",
        );
        let body = remote.body(&[b"jpeg"], "What card?", Some("root ::= \"{}\""), 240);
        assert_eq!(body["model"], "Qwen3.8-Flash-Next");
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            content[0]["image_url"]["url"],
            "data:image/jpeg;base64,anBlZw=="
        );
        assert_eq!(content[1]["text"], "What card?");
        assert_eq!(body["grammar"], "root ::= \"{}\"");
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        // A question about text alone has no picture, and no grammar means no field.
        let body = remote.body(&[], "Which listings?", None, 40);
        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 1);
        assert!(body.get("grammar").is_none());
    }

    #[test]
    fn reads_the_answer_without_a_thought() {
        let response = json!({ "choices": [{ "message": { "content": "<think>hm</think>\n{\"name\": \"Pikachu\"}" } }] });
        assert_eq!(answer_of(&response).unwrap(), "{\"name\": \"Pikachu\"}");
        assert!(answer_of(&json!({ "error": "no" })).is_err());
    }
}
