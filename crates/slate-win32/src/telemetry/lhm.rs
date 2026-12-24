//! Optional LibreHardwareMonitor loopback-only HTTP client (`127.0.0.1`, `localhost`, `[::1]`).

use std::time::{Duration, Instant};

use slate_core::{ExternalTelemetry, is_loopback_endpoint, parse_lhm_json, select_lhm_telemetry};

use crate::http::http_get_bytes;

const LHM_TIMEOUT_MS: i32 = 500;
const LHM_MAX_BYTES: usize = 16 * 1024 * 1024; // 16 MiB cap
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct LhmHttpClient {
    next_retry: Option<Instant>,
    last_error: String,
}

impl LhmHttpClient {
    pub(crate) fn new() -> Self {
        Self {
            next_retry: None,
            last_error: String::new(),
        }
    }

    pub(crate) fn poll(&mut self, endpoint: &str, now: Instant) -> (ExternalTelemetry, String) {
        if !is_loopback_endpoint(endpoint) {
            return (
                ExternalTelemetry::default(),
                format!("LHM: skipped (non-loopback endpoint '{endpoint}')"),
            );
        }
        if let Some(t) = self.next_retry
            && now < t
        {
            let rem = t.saturating_duration_since(now).as_secs();
            return (
                ExternalTelemetry::default(),
                format!("LHM: backoff {rem}s (last: {})", self.last_error),
            );
        }
        match http_get_bytes(endpoint, LHM_TIMEOUT_MS, LHM_MAX_BYTES) {
            Ok(bytes) => {
                let samples = parse_lhm_json(&bytes);
                let tel = select_lhm_telemetry(&samples);
                if !tel.reachable {
                    self.last_error = format!("parsed {} samples, no usable sensors", samples.len());
                    self.next_retry = Some(now + RETRY_INTERVAL);
                    (tel, format!("LHM: {}", self.last_error))
                } else {
                    self.next_retry = None;
                    self.last_error.clear();
                    let status = format!(
                        "LHM: ok ({} samples) -> CPU temp={:?} power={:?}",
                        samples.len(),
                        tel.cpu_temp_c,
                        tel.cpu_power_w
                    );
                    (tel, status)
                }
            }
            Err(err) => {
                self.last_error = err.to_string();
                self.next_retry = Some(now + RETRY_INTERVAL);
                (
                    ExternalTelemetry::default(),
                    format!("LHM: unreachable ({})", self.last_error),
                )
            }
        }
    }
}
