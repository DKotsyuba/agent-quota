//! Hook surface: Bridge Pull v1 producer and shared outage notice.

/// Opt-in Bridge Pull v1 producer over stdio with no local state.
pub(crate) mod pull;

/// Formats the bounded single-line outage notice used by the Bridge Pull producer.
pub(crate) fn unavailable_notice() -> String {
    let minutes = std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_secs()
        / 60;
    format!(
        "Quota unavailable since {:02}:{:02}Z",
        minutes / 60 % 24,
        minutes % 60
    )
}
