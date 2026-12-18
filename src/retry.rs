//! Retries for the transcription requests.

use std::time::Duration;

use anyhow::Result;
use reqwest::{Response, StatusCode};

const MAX_ATTEMPTS: u32 = 3;

pub enum Retry {
    After(Duration, anyhow::Error),
    Never(anyhow::Error),
}

impl Retry {
    /// For requests that got no response, such as connection errors.
    pub fn network(err: reqwest::Error) -> Self {
        Self::After(Duration::from_millis(300), err.into())
    }

    /// For non-2xx responses. Rate limits and server errors are retried,
    /// after the `retry-after` delay if there is one.
    pub async fn from_response(service: &str, resp: Response) -> Self {
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<f64>().ok())
            .map(|secs| Duration::from_secs_f64(secs.clamp(0.0, 10.0)));
        let body = resp.text().await.unwrap_or_default();
        let err = anyhow::anyhow!("{service} returned {status}: {body}");
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            Self::After(retry_after.unwrap_or(Duration::from_secs(1)), err)
        } else {
            Self::Never(err)
        }
    }
}

/// Calls `request` until it succeeds, fails for good or runs out of attempts.
pub async fn with_retries<T, F>(service: &str, mut request: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T, Retry>>,
{
    let mut attempt = 0;
    loop {
        attempt += 1;
        match request().await {
            Ok(value) => return Ok(value),
            Err(Retry::After(wait, err)) if attempt < MAX_ATTEMPTS => {
                tracing::warn!("{service} attempt {attempt} failed, retrying in {wait:?}: {err:#}");
                tokio::time::sleep(wait).await;
            }
            Err(Retry::After(_, err) | Retry::Never(err)) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[tokio::test]
    async fn retries_temporary_failures() {
        let mut calls = 0;
        let result = with_retries("test", || {
            calls += 1;
            let result = if calls < 3 {
                Err(Retry::After(Duration::ZERO, anyhow!("busy")))
            } else {
                Ok("done")
            };
            async { result }
        })
        .await;
        assert_eq!(result.unwrap(), "done");
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn gives_up_after_the_last_attempt() {
        let mut calls = 0;
        let result: Result<()> = with_retries("test", || {
            calls += 1;
            async { Err(Retry::After(Duration::ZERO, anyhow!("busy"))) }
        })
        .await;
        assert_eq!(result.unwrap_err().to_string(), "busy");
        assert_eq!(calls, MAX_ATTEMPTS);
    }

    #[tokio::test]
    async fn does_not_retry_permanent_failures() {
        let mut calls = 0;
        let result: Result<()> = with_retries("test", || {
            calls += 1;
            async { Err(Retry::Never(anyhow!("bad key"))) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }
}
