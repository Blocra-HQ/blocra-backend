//! Keeps a free Render instance awake. Free web services sleep after 15
//! minutes without inbound requests, which would also stop the ledger
//! collector. Every few minutes the server requests its own health check
//! through its public URL, which Render counts as a visit.
//!
//! The URL is `KEEP_ALIVE_URL`, else `RENDER_EXTERNAL_URL` (set by Render on
//! every web service). Elsewhere neither is set and nothing runs.
//! `KEEP_ALIVE_MINUTES` sets the interval (default 10, kept between 1 and 14);
//! `KEEP_ALIVE=false` turns it off.

use std::time::Duration;

/// The health URL to ping, if keep-alive applies here.
pub fn target() -> Option<String> {
    if std::env::var("KEEP_ALIVE").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")) {
        return None;
    }
    let base = std::env::var("KEEP_ALIVE_URL")
        .or_else(|_| std::env::var("RENDER_EXTERNAL_URL"))
        .ok()?
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !base.starts_with("http") {
        return None;
    }
    Some(if base.ends_with("/api/health") { base } else { format!("{base}/api/health") })
}

fn interval() -> Duration {
    let minutes = std::env::var("KEEP_ALIVE_MINUTES").ok().and_then(|m| m.trim().parse::<u64>().ok()).unwrap_or(10);
    Duration::from_secs(minutes.clamp(1, 14) * 60)
}

/// Starts the background ping when a target is configured.
pub fn spawn() {
    let Some(url) = target() else {
        return;
    };
    let every = interval();
    log::info!("Keep-alive: requesting {url} every {} minutes", every.as_secs() / 60);
    tokio::spawn(async move {
        let client = match reqwest::Client::builder().timeout(Duration::from_secs(30)).build() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("Keep-alive disabled: {e}");
                return;
            }
        };
        let mut ticker = tokio::time::interval(every);
        ticker.tick().await; // the first tick fires at once; skip it
        loop {
            ticker.tick().await;
            match client.get(&url).header("User-Agent", "blocra-keep-alive").send().await {
                Ok(r) if r.status().is_success() => log::debug!("Keep-alive ok"),
                Ok(r) => log::warn!("Keep-alive: {url} answered {}", r.status()),
                Err(e) => log::warn!("Keep-alive request failed: {e}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // Env vars are process-wide, so the cases run in one test.
    #[test]
    fn picks_the_url_and_honours_the_switch() {
        std::env::remove_var("KEEP_ALIVE_URL");
        std::env::remove_var("RENDER_EXTERNAL_URL");
        std::env::remove_var("KEEP_ALIVE");
        assert_eq!(target(), None, "nothing set: off");

        std::env::set_var("RENDER_EXTERNAL_URL", "https://blocra-api.onrender.com/");
        assert_eq!(target().as_deref(), Some("https://blocra-api.onrender.com/api/health"));

        std::env::set_var("KEEP_ALIVE_URL", "https://example.test/api/health");
        assert_eq!(target().as_deref(), Some("https://example.test/api/health"), "explicit URL wins");

        std::env::set_var("KEEP_ALIVE", "false");
        assert_eq!(target(), None, "switched off");

        std::env::remove_var("KEEP_ALIVE");
        std::env::remove_var("KEEP_ALIVE_URL");
        std::env::remove_var("RENDER_EXTERNAL_URL");
        std::env::set_var("KEEP_ALIVE_MINUTES", "99");
        assert_eq!(interval(), Duration::from_secs(14 * 60), "kept under Render's 15-minute idle limit");
        std::env::remove_var("KEEP_ALIVE_MINUTES");
    }
}
