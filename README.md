# groq-telegram-whisper

A Telegram bot that transcribes voice messages with
[Deepgram](https://deepgram.com) Nova-3 and replies with the text, labelling
who is speaking when there are several people. Groq's Whisper can be enabled as
a fallback.

It handles voice messages, audio files and video notes.

## How it stays fast

Nearly all the latency is network time: downloading the file from Telegram
and the transcription round trip. The bot keeps both short:

- **No transcoding.** Telegram voice notes are Ogg/Opus, which Groq and
  Deepgram accept as-is, so the file is uploaded unchanged in a single request.
- **Warm connections.** One pooled HTTP/2 client is shared, and connections
  to the transcription services are opened at startup, so later requests skip
  the TCP and TLS handshakes.

While it works, the bot shows "typing…" in the chat.

## Speaker labels

When a recording has several people, the reply looks like this:

```
🔵 Are you coming tonight?
🟠 Yes, around eight.
```

Each colour is a person. When people talk over each other, sentences are kept
whole and short interruptions are moved after them. Recordings with one speaker
are not labelled. Requests opt out of Deepgram's
model training.

Detection happens on Deepgram's side, so it adds no load to the server. Labels
can be wrong when people talk over each other or say only a word or two.

## Groq

Groq is off by default, and nothing is sent to it. To turn it on, set
`GROQ_ENABLED=true` and `GROQ_API_KEY`. It then takes over when Deepgram fails,
or handles everything if `DEEPGRAM_API_KEY` isn't set. It can't tell speakers
apart, so its replies have no labels.

## Setup

1. Create a bot with [@BotFather](https://t.me/BotFather) and get the token.
2. Get an API key at <https://console.deepgram.com>.
3. Copy `.env.example` to `.env` and fill it in.

### Docker

```sh
docker build -t groq-telegram-whisper .
docker run --rm --env-file .env groq-telegram-whisper
```

### From source

You need Rust 1.88 or newer.

```sh
set -a; . ./.env; set +a
cargo run --release
```

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `TELEGRAM_BOT_TOKEN` | required | Bot token from BotFather |
| `DEEPGRAM_API_KEY` | required | Deepgram API key. Optional if Groq is enabled |
| `WHISPER_LANGUAGE` | auto-detect | ISO-639-1 code, e.g. `it`. Setting it is slightly faster and more accurate |
| `ALLOWED_USER_IDS` | anyone | Comma-separated Telegram user IDs. Send `/start` to the bot to see yours |
| `RUST_LOG` | `info` | Log level |
| `GROQ_ENABLED` | `false` | Set to `true` to use Groq as the fallback |
| `GROQ_API_KEY` | none | Groq API key, required if Groq is enabled |
| `GROQ_MODEL` | `whisper-large-v3-turbo` | Any Groq speech-to-text model |

429 and 5xx responses are retried, and the `retry-after` header is
respected.

## Limits

- Bots can only download files up to 20 MB, so longer files are rejected
  with an error message.
- Transcriptions longer than 4096 characters are split into several messages.
