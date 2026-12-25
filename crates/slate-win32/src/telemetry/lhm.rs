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

    pub(crate) fn poll(
        &mut self,
        endpoint: &str,
        now: Instant,
        collect_diag: bool,
    ) -> (ExternalTelemetry, String) {
        if !is_loopback_endpoint(endpoint) {
            let status = if collect_diag {
                format!("LHM: skipped (non-loopback endpoint '{endpoint}')")
            } else {
                String::new()
            };
            return (ExternalTelemetry::default(), status);
        }
        if let Some(t) = self.next_retry
            && now < t
        {
            let status = if collect_diag {
                let rem = t.saturating_duration_since(now).as_secs();
                format!("LHM: backoff {rem}s (last: {})", self.last_error)
            } else {
                String::new()
            };
            return (ExternalTelemetry::default(), status);
        }
        match http_get_bytes(endpoint, LHM_TIMEOUT_MS, LHM_MAX_BYTES) {
            Ok(bytes) => {
                let samples = parse_lhm_json(&bytes);
                let tel = select_lhm_telemetry(&samples);
                if !tel.reachable {
                    self.next_retry = Some(now + RETRY_INTERVAL);
                    let status = if collect_diag {
                        self.last_error =
                            format!("parsed {} samples, no usable sensors", samples.len());
                        format!("LHM: {}", self.last_error)
                    } else {
                        String::new()
                    };
                    (tel, status)
                } else {
                    self.next_retry = None;
                    self.last_error.clear();
                    let status = if collect_diag {
                        format!(
                            "LHM: ok ({} samples) -> CPU temp={:?} power={:?}",
                            samples.len(),
                            tel.cpu_temp_c,
                            tel.cpu_power_w
                        )
                    } else {
                        String::new()
                    };
                    (tel, status)
                }
            }
            Err(err) => {
                self.next_retry = Some(now + RETRY_INTERVAL);
                let status = if collect_diag {
                    self.last_error = err.to_string();
                    format!("LHM: unreachable ({})", self.last_error)
                } else {
                    String::new()
                };
                (ExternalTelemetry::default(), status)
            }
        }
    }
}
