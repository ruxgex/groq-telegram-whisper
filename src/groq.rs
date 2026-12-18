//! Groq speech-to-text client (OpenAI-compatible transcription endpoint).

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;

use crate::retry::{Retry, with_retries};

const BASE: &str = "https://api.groq.com/openai/v1";

#[derive(Clone)]
pub struct Groq {
    http: Client,
    api_key: String,
    model: String,
    language: Option<String>,
}

#[derive(Deserialize)]
struct Transcription {
    text: String,
}

impl Groq {
    pub fn new(http: Client, api_key: String, model: String, language: Option<String>) -> Self {
        Self {
            http,
            api_key,
            model,
            language,
        }
    }

    /// Validates the API key and opens a pooled TLS connection so the first
    /// transcription doesn't pay for the handshake.
    pub async fn warm_up(&self) -> Result<()> {
        self.http
            .get(format!("{BASE}/models"))
            .bearer_auth(&self.api_key)
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()
            .context("Groq API key check failed")?;
        Ok(())
    }

    pub async fn transcribe(&self, audio: Vec<u8>, file_name: &str) -> Result<String> {
        with_retries("groq", || self.request(audio.clone(), file_name)).await
    }

    async fn request(&self, audio: Vec<u8>, file_name: &str) -> Result<String, Retry> {
        let mut form = Form::new()
            .part("file", Part::bytes(audio).file_name(file_name.to_owned()))
            .text("model", self.model.clone())
            .text("response_format", "json")
            .text("temperature", "0");
        if let Some(language) = &self.language {
            form = form.text("language", language.clone());
        }

        let resp = self
            .http
            .post(format!("{BASE}/audio/transcriptions"))
            .bearer_auth(&self.api_key)
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(Retry::network)?;

        if !resp.status().is_success() {
            return Err(Retry::from_response("Groq", resp).await);
        }
        let body: Transcription = resp
            .json()
            .await
            .map_err(|e| Retry::Never(anyhow::Error::from(e).context("invalid Groq response")))?;
        Ok(body.text.trim().to_owned())
    }
}
