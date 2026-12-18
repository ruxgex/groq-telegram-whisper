//! Deepgram speech-to-text client, used for its speaker detection.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, Url};
use serde::Deserialize;

use crate::retry::{Retry, with_retries};

const BASE: &str = "https://api.deepgram.com/v1";
const MODEL: &str = "nova-3";
const SPEAKER_LABELS: [&str; 8] = ["🔵", "🟠", "🟢", "🟣", "🟡", "🔴", "🟤", "⚪"];
/// Longest run of words treated as an interruption or a speaker mix-up, rather
/// than as a turn of its own.
const MAX_FRAGMENT_WORDS: usize = 5;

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

/// Part of a sentence, or a whole one, said by one speaker.
struct Piece {
    speaker: u32,
    text: String,
    words: usize,
}

impl Piece {
    fn ends_sentence(&self) -> bool {
        self.text.ends_with(['.', '?', '!', '…', '。', '？', '！'])
    }

    fn append(&mut self, other: &Piece) {
        self.text.push(' ');
        self.text.push_str(&other.text);
        self.words += other.words;
    }
}

/// Cuts the words wherever the speaker changes or a sentence ends.
fn split_pieces(words: &[Word]) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    for word in words {
        let last = pieces.last_mut();
        let current = last.as_ref().map(|p| p.speaker);
        let piece = Piece {
            speaker: word.speaker.or(current).unwrap_or_default(),
            text: word.punctuated_word.as_ref().unwrap_or(&word.word).clone(),
            words: 1,
        };
        match last {
            Some(last) if last.speaker == piece.speaker && !last.ends_sentence() => {
                last.append(&piece);
            }
            _ => pieces.push(piece),
        }
    }
    pieces
}

/// Puts sentences back together when people talk over each other, as Deepgram
/// then switches speaker halfway through them.
fn join_sentences(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    for piece in pieces {
        // Someone resuming after a short interruption: finish their sentence
        // first, which leaves the interruption after it.
        let mut interruption = 0;
        let resumed = out.iter().rposition(|p| {
            if p.speaker == piece.speaker {
                return true;
            }
            interruption += p.words;
            false
        });
        if let Some(i) = resumed
            && interruption <= MAX_FRAGMENT_WORDS
            && !out[i].ends_sentence()
        {
            out[i].append(&piece);
            continue;
        }

        // A lowercase start continues the previous sentence, so one of the two
        // speakers is probably wrong. Trust the one with more words.
        if let Some(last) = out.last_mut()
            && !last.ends_sentence()
            && piece.text.starts_with(char::is_lowercase)
            && last.words.min(piece.words) <= MAX_FRAGMENT_WORDS
        {
            if piece.words > last.words {
                last.speaker = piece.speaker;
            }
            last.append(&piece);
            continue;
        }
        out.push(piece);
    }
    out
}

/// Returns the plain transcript for a single speaker, or one line per turn for
/// several, each starting with the speaker's colour.
fn format_transcript(alt: &Alternative) -> String {
    let mut turns: Vec<Piece> = Vec::new();
    for piece in join_sentences(split_pieces(&alt.words)) {
        match turns.last_mut() {
            Some(turn) if turn.speaker == piece.speaker => turn.append(&piece),
            _ => turns.push(piece),
        }
    }
    if turns.len() < 2 {
        return alt.transcript.trim().to_owned();
    }

    // Give out colours in the order people first speak.
    let mut speakers: Vec<u32> = Vec::new();
    let lines: Vec<String> = turns
        .iter()
        .map(|turn| {
            let index = speakers
                .iter()
                .position(|&s| s == turn.speaker)
                .unwrap_or_else(|| {
                    speakers.push(turn.speaker);
                    speakers.len() - 1
                });
            match SPEAKER_LABELS.get(index) {
                Some(label) => format!("{label} {}", turn.text),
                None => format!("Person {}: {}", index + 1, turn.text),
            }
        })
        .collect();
    lines.join("\n")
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

    /// Builds an alternative from runs of words by the same speaker.
    fn conversation(runs: &[(u32, &str)]) -> Alternative {
        let words: Vec<(&str, Option<u32>)> = runs
            .iter()
            .flat_map(|&(speaker, text)| text.split(' ').map(move |w| (w, Some(speaker))))
            .collect();
        alternative("plain transcript", &words)
    }

    #[test]
    fn several_speakers_are_labelled_per_turn() {
        let alt = conversation(&[
            (0, "Vieni stasera?"),
            (1, "Sì, alle otto. Porto il vino."),
            (0, "Perfetto."),
        ]);
        assert_eq!(
            format_transcript(&alt),
            "🔵 Vieni stasera?\n🟠 Sì, alle otto. Porto il vino.\n🔵 Perfetto."
        );
    }

    #[test]
    fn speakers_are_numbered_by_first_appearance() {
        let alt = conversation(&[(3, "A."), (0, "B.")]);
        assert_eq!(format_transcript(&alt), "🔵 A.\n🟠 B.");
    }

    #[test]
    fn words_without_speaker_stay_in_the_current_turn() {
        let alt = alternative("A b. C.", &[("A", Some(0)), ("b.", None), ("C.", Some(1))]);
        assert_eq!(format_transcript(&alt), "🔵 A b.\n🟠 C.");
        let alt = alternative("A b.", &[("A", None), ("b.", None)]);
        assert_eq!(format_transcript(&alt), "A b.");
    }

    #[test]
    fn interruptions_go_after_the_sentence() {
        let alt = conversation(&[
            (0, "Mi devi fare un"),
            (1, "Certo"),
            (0, "favore, vieni con me."),
        ]);
        assert_eq!(
            format_transcript(&alt),
            "🔵 Mi devi fare un favore, vieni con me.\n🟠 Certo"
        );
    }

    #[test]
    fn a_sentence_split_between_speakers_goes_to_the_main_one() {
        let alt = conversation(&[
            (0, "Ti piace?"),
            (0, "Non"),
            (1, "ha alcun senso quello che abbiamo visto."),
        ]);
        assert_eq!(
            format_transcript(&alt),
            "🔵 Ti piace?\n🟠 Non ha alcun senso quello che abbiamo visto."
        );
    }

    #[test]
    fn long_turns_without_punctuation_are_kept_apart() {
        let alt = conversation(&[
            (0, "allora vieni a cena da noi stasera"),
            (1, "volentieri arrivo verso le otto e mezza"),
        ]);
        assert_eq!(
            format_transcript(&alt),
            "🔵 allora vieni a cena da noi stasera\n🟠 volentieri arrivo verso le otto e mezza"
        );
    }

    #[test]
    fn overlapping_conversation_stays_readable() {
        let alt = conversation(&[
            (0, "Nell'NCLU."),
            (1, "Ruggi tu mi devi fare un"),
            (0, "Oggettivamente"),
            (
                1,
                "Quando andiamo a vedere questi film, per favore, devi venire con me.",
            ),
            (2, "Ma scusa, ma non senso quello"),
            (
                0,
                "che abbiamo visto, non Perché? Senso ciò che abbiamo visto.",
            ),
            (1, "Stai sentendo, no?"),
            (0, "Non"),
            (2, "alcun senso ciò che abbiamo visto finora. Perfetto."),
            (1, "Grazie."),
        ]);
        assert_eq!(
            format_transcript(&alt),
            "🔵 Nell'NCLU.\n\
             🟠 Ruggi tu mi devi fare un Quando andiamo a vedere questi film, per favore, devi venire con me.\n\
             🔵 Oggettivamente\n\
             🟢 Ma scusa, ma non senso quello che abbiamo visto, non Perché?\n\
             🔵 Senso ciò che abbiamo visto.\n\
             🟠 Stai sentendo, no?\n\
             🟢 Non alcun senso ciò che abbiamo visto finora. Perfetto.\n\
             🟠 Grazie."
        );
    }

    #[test]
    fn silence_is_empty() {
        assert_eq!(format_transcript(&alternative("", &[])), "");
    }
}
