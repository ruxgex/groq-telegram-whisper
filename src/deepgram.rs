//! Deepgram speech-to-text client, used for its speaker detection.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, Url};
use serde::Deserialize;

use crate::retry::{Retry, with_retries};

const BASE: &str = "https://api.deepgram.com/v1";
const MODEL: &str = "nova-3";

#[derive(Clone)]
pub struct Deepgram {
    http: Client,
    api_key: String,
    listen_url: Url,
}

#[derive(Deserialize)]
struct Response {
    results: Results,
}

#[derive(Deserialize)]
struct Results {
    channels: Vec<Channel>,
}

#[derive(Deserialize)]
struct Channel {
    alternatives: Vec<Alternative>,
}

#[derive(Deserialize)]
struct Alternative {
    transcript: String,
    #[serde(default)]
    words: Vec<Word>,
}

#[derive(Deserialize)]
struct Word {
    word: String,
    punctuated_word: Option<String>,
    speaker: Option<u32>,
}

impl Deepgram {
    pub fn new(http: Client, api_key: String, language: Option<&str>) -> Result<Self> {
        let listen_url = Url::parse_with_params(
            &format!("{BASE}/listen"),
            [
                ("model", MODEL),
                // Detecting one language per message was clearly more accurate
                // on Italian than the mixed-language mode, `language=multi`.
                match language {
                    Some(language) => ("language", language),
                    None => ("detect_language", "true"),
                },
                ("smart_format", "true"),
                ("diarize_model", "latest"),
                // Keep users' voice messages out of Deepgram's model training.
                ("mip_opt_out", "true"),
            ],
        )?;
        Ok(Self {
            http,
            api_key,
            listen_url,
        })
    }

    /// Validates the API key and opens a pooled TLS connection so the first
    /// transcription doesn't pay for the handshake.
    pub async fn warm_up(&self) -> Result<()> {
        self.http
            .get(format!("{BASE}/auth/token"))
            .header("Authorization", format!("Token {}", self.api_key))
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()
            .context("Deepgram API key check failed")?;
        Ok(())
    }

    /// Transcribes `audio`, labelling each speaker if there are several.
    pub async fn transcribe(&self, audio: Vec<u8>) -> Result<String> {
        with_retries("deepgram", || self.request(audio.clone())).await
    }

    async fn request(&self, audio: Vec<u8>) -> Result<String, Retry> {
        let resp = self
            .http
            .post(self.listen_url.clone())
            .header("Authorization", format!("Token {}", self.api_key))
            // Deepgram detects the actual format from the data.
            .header("Content-Type", "application/octet-stream")
            .body(audio)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(Retry::network)?;

        if !resp.status().is_success() {
            return Err(Retry::from_response("Deepgram", resp).await);
        }
        let body: Response = resp.json().await.map_err(|e| {
            Retry::Never(anyhow::Error::from(e).context("invalid Deepgram response"))
        })?;
        let alternative = body
            .results
            .channels
            .into_iter()
            .next()
            .and_then(|c| c.alternatives.into_iter().next())
            .ok_or_else(|| Retry::Never(anyhow::anyhow!("Deepgram returned no transcript")))?;
        Ok(format_transcript(&alternative))
    }
}

/// Returns the plain transcript for a single speaker, or one labelled
/// paragraph per turn for several.
fn format_transcript(alt: &Alternative) -> String {
    let mut turns: Vec<(u32, String)> = Vec::new();
    for word in &alt.words {
        let text = word.punctuated_word.as_deref().unwrap_or(&word.word);
        match turns.last_mut() {
            Some((speaker, turn)) if word.speaker.is_none_or(|s| s == *speaker) => {
                turn.push(' ');
                turn.push_str(text);
            }
            _ => turns.push((word.speaker.unwrap_or_default(), text.to_owned())),
        }
    }
    if turns.len() < 2 {
        return alt.transcript.trim().to_owned();
    }

    // Number people in the order they first speak.
    let mut speakers: Vec<u32> = Vec::new();
    let turns: Vec<String> = turns
        .into_iter()
        .map(|(speaker, turn)| {
            let index = speakers
                .iter()
                .position(|&s| s == speaker)
                .unwrap_or_else(|| {
                    speakers.push(speaker);
                    speakers.len() - 1
                });
            format!("Person {}: {turn}", index + 1)
        })
        .collect();
    turns.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alternative(transcript: &str, words: &[(&str, Option<u32>)]) -> Alternative {
        Alternative {
            transcript: transcript.into(),
            words: words
                .iter()
                .map(|&(w, speaker)| Word {
                    word: w.to_lowercase(),
                    punctuated_word: Some(w.into()),
                    speaker,
                })
                .collect(),
        }
    }

    #[test]
    fn one_speaker_is_not_labelled() {
        let alt = alternative(
            " Ciao a tutti. ",
            &[("Ciao", Some(0)), ("a", Some(0)), ("tutti.", Some(0))],
        );
        assert_eq!(format_transcript(&alt), "Ciao a tutti.");
    }

    #[test]
    fn several_speakers_are_labelled_per_turn() {
        let alt = alternative(
            "Vieni stasera? Sì, alle otto. Perfetto.",
            &[
                ("Vieni", Some(0)),
                ("stasera?", Some(0)),
                ("Sì,", Some(1)),
                ("alle", Some(1)),
                ("otto.", Some(1)),
                ("Perfetto.", Some(0)),
            ],
        );
        assert_eq!(
            format_transcript(&alt),
            "Person 1: Vieni stasera?\n\nPerson 2: Sì, alle otto.\n\nPerson 1: Perfetto."
        );
    }

    #[test]
    fn speakers_are_numbered_by_first_appearance() {
        let alt = alternative("A. B.", &[("A.", Some(3)), ("B.", Some(0))]);
        assert_eq!(format_transcript(&alt), "Person 1: A.\n\nPerson 2: B.");
    }

    #[test]
    fn words_without_speaker_stay_in_the_current_turn() {
        let alt = alternative("A b. C.", &[("A", Some(0)), ("b.", None), ("C.", Some(1))]);
        assert_eq!(format_transcript(&alt), "Person 1: A b.\n\nPerson 2: C.");
        let alt = alternative("A b.", &[("A", None), ("b.", None)]);
        assert_eq!(format_transcript(&alt), "A b.");
    }

    #[test]
    fn silence_is_empty() {
        assert_eq!(format_transcript(&alternative("", &[])), "");
    }
}
