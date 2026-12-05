use crate::agent::{Agent, Slip, retry_delay};
use crate::config::Config;
use crate::{printers, slips};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Give up a job after persistent spooler errors; the server then shows it as failed.
const GIVE_UP: Duration = Duration::from_secs(15 * 60);
const POLL: Duration = Duration::from_secs(2);
// Keep stable evidence fresh for clients using the agent's 90-second age limit.
const REPORT_PRINTERS: Duration = Duration::from_secs(45);
const SCAN_PRINTERS: Duration = Duration::from_secs(30);
const PRINTER_REVISION: &str = "X-Restora-Printer-Revision";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    #[serde(rename = "_id")]
    id: String,
    printer: String,
    kind: String,
    order_key: String,
    width: usize,
    copies: u32,
    order: slips::Order,
    #[serde(default)]
    header: slips::Header,
}

/// Retry state lives across polls; a job that disappears from the server
/// is never retried by a long-running detached retry loop.
struct Trying {
    first: Instant,
    attempts: u32,
    next: Instant,
}

/// Preserve server FIFO independently for every physical printer.
/// A blocked kitchen printer must not stop a receipt on another printer.
fn oldest_per_printer(jobs: Vec<Job>) -> Vec<Job> {
    let mut seen = HashSet::new();
    jobs.into_iter()
        .filter(|job| seen.insert(job.printer.clone()))
        .collect()
}

/// One attempt only. Errors are scheduled for a later poll, so cancellation
/// on the backend prevents future retries. The per-printer lock is in Agent.
async fn attempt(
    agent: Arc<Agent>,
    config: Config,
    url: String,
    mut job: Job,
    trying: Arc<Mutex<HashMap<String, Trying>>>,
) {
    let active_pairing = |agent: &Agent| {
        agent
            .config
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|current| current.token == config.token && current.api == config.api)
    };
    if !active_pairing(&agent) {
        return;
    }
    if job.kind == "receipt" {
        job.header.logo_file = crate::logo::load(job.header.logo.as_deref()).await;
    }

    let job_id = job.id.clone();
    let printer = job.printer.clone();
    let print_agent = agent.clone();
    let expected_token = config.token.clone();
    let expected_api = config.api.clone();
    let result = tokio::task::spawn_blocking(move || {
        let same_pairing = print_agent
            .config
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|current| current.token == expected_token && current.api == expected_api);
        if !same_pairing {
            return Err("Agent connection changed while the print job was waiting".to_string());
        }
        let slip = Slip {
            printer: &job.printer,
            kind: &job.kind,
            order_key: &job.order_key,
            width: job.width,
            copies: job.copies,
            order: &job.order,
            header: &job.header,
        };
        print_agent.print(&slip)
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));

    if !active_pairing(&agent) {
        // The owner switched or removed the agent. Never report this job with a stale token.
        return;
    }
    let report = match result {
        Ok(_) => {
            trying.lock().unwrap().remove(&job_id);
            serde_json::json!({ "status": "printed" })
        }
        Err(error) => {
            let (expired, attempt) = {
                let mut retries = trying.lock().unwrap();
                let item = retries.entry(job_id.clone()).or_insert_with(|| Trying {
                    first: Instant::now(),
                    attempts: 0,
                    next: Instant::now(),
                });
                item.next = Instant::now() + retry_delay(item.attempts);
                item.attempts += 1;
                let expired = item.first.elapsed() >= GIVE_UP;
                let attempt = item.attempts;
                if expired {
                    retries.remove(&job_id);
                }
                (expired, attempt)
            };
            if !expired {
                tracing::warn!("{printer} failed print attempt {attempt}: {error}");
                return;
            }
            serde_json::json!({ "status": "failed", "error": error })
        }
    };

    // A lost acknowledgment is harmless: a durable local key suppresses the
    // next submission, while the backend accepts repeat result reports.
    if let Err(error) = agent
        .http
        .post(format!("{url}/jobs/{job_id}"))
        .bearer_auth(&config.token)
        .json(&report)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
    {
        tracing::warn!("cannot report print job {job_id} to Restora: {error}");
    }
}

/// Deterministic wire revision: timestamps change on every scan but do not
/// warrant a new PUT unless names, state or reporting source change.
fn printer_fingerprint(
    names: &[String],
    statuses: &[crate::printer_state::PrinterHealth],
    wpp: Option<bool>,
) -> String {
    serde_json::to_string(&(
        names,
        statuses
            .iter()
            .map(|p| (&p.system_name, &p.port, p.state, p.source))
            .collect::<Vec<_>>(),
        wpp,
    ))
    .unwrap_or_default()
}

fn report_due(previous: &str, next: &str, elapsed: Duration) -> bool {
    previous != next || elapsed >= REPORT_PRINTERS
}

fn status_retry_delay(failures: u32) -> Duration {
    Duration::from_secs((4_u64 << failures.saturating_sub(1).min(3)).min(30))
}

fn same_pairing(agent: &Agent, config: &Config) -> bool {
    agent
        .config
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|current| current.token == config.token && current.api == config.api)
}

// A timeout on spawn_blocking does not cancel Winspool. Monitor the same
// synchronous call until completion so a slow, successful result is not lost.
type ScanResult = (
    Result<Vec<crate::printer_state::WinPrinter>, String>,
    Option<Vec<String>>,
    Option<bool>,
);

async fn take_finished<T>(
    job: &mut Option<tokio::task::JoinHandle<T>>,
) -> Option<Result<T, tokio::task::JoinError>> {
    if job.as_ref().is_some_and(|handle| handle.is_finished()) {
        Some(job.take()?.await)
    } else {
        None
    }
}

/// Polling and Windows printer reporting remain responsive while one physical
/// printer/driver stalls. At most one oldest pending job per printer is active.
/// The permit lives on the synchronous worker, not on the async
/// caller. Dropping a Tokio JoinHandle does not cancel a blocking Win32 call.
struct DiscoveryPermit(Arc<AtomicBool>);

impl DiscoveryPermit {
    fn acquire(busy: Arc<AtomicBool>) -> Option<Self> {
        if busy.swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(Self(busy))
        }
    }
}

impl Drop for DiscoveryPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub async fn monitor_printers(agent: Arc<Agent>) {
    let mut reported = Instant::now() - REPORT_PRINTERS;
    let mut scanned = Instant::now() - SCAN_PRINTERS;
    let mut discovery: Option<tokio::task::JoinHandle<ScanResult>> = None;
    let mut last_sent = String::new();
    let mut last_pairing: Option<(String, String)> = None;
    let mut failures = 0_u32;
    let mut next_report = Instant::now();

    loop {
        tokio::time::sleep(POLL).await;
        match take_finished(&mut discovery).await {
            Some(Ok((Ok(queues), interfaces, wpp))) => {
                agent.set_windows_printers_with_pnp(queues, interfaces.as_deref());
                agent.set_wpp(wpp);
            }
            Some(Ok((Err(error), _, _))) => {
                tracing::warn!("printer discovery failed; retaining cached evidence: {error}");
            }
            Some(Err(error)) => tracing::warn!("printer discovery task failed: {error}"),
            None => {}
        }

        if discovery.is_none()
            && (scanned.elapsed() >= SCAN_PRINTERS || agent.refresh_pending.load(Ordering::Acquire))
            && let Some(permit) = DiscoveryPermit::acquire(agent.discovery_busy.clone())
        {
            // Consume the event only when a scan can actually start.
            agent.refresh_pending.swap(false, Ordering::AcqRel);
            scanned = Instant::now();
            discovery = Some(tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let queues = printers::list();
                #[cfg(windows)]
                let interfaces = match crate::usb_pnp::list_present() {
                    Ok(interfaces) => Some(interfaces),
                    Err(error) => {
                        tracing::warn!("USBPRINT PnP discovery failed: {error}");
                        None
                    }
                };
                #[cfg(not(windows))]
                let interfaces: Option<Vec<String>> = None;
                (
                    queues,
                    interfaces,
                    crate::windows_environment::effective_wpp(),
                )
            }));
        }

        // Even an unpaired PC must populate the local printer list; pairing
        // and network reporting remain gated by a valid Restora token.
        let Some(config) = agent.config.lock().unwrap().clone() else {
            last_pairing = None;
            continue;
        };
        let url = format!("{}/print-agent", config.api);
        let pairing = (config.api.clone(), config.token.clone());
        if last_pairing.as_ref() != Some(&pairing) {
            last_pairing = Some(pairing);
            failures = 0;
            next_report = Instant::now();
            last_sent.clear();
            reported = Instant::now() - REPORT_PRINTERS;
            agent.request_printer_refresh();
        }

        // Keep the legacy names array; report status in new optional fields.
        // checkedAt changes are intentionally excluded from the revision fingerprint.
        if let Some(names) = agent.windows_printers() {
            let statuses = agent.printer_health().unwrap_or_default();
            let fingerprint = printer_fingerprint(&names, &statuses, agent.wpp());
            if Instant::now() >= next_report
                && report_due(&last_sent, &fingerprint, reported.elapsed())
            {
                let reply = agent
                    .http
                    .put(format!("{url}/printers"))
                    .bearer_auth(&config.token)
                    .json(&serde_json::json!({
                        "version": env!("CARGO_PKG_VERSION"),
                        "printers": names,
                        "printerStatuses": statuses,
                        "wpp": agent.wpp().map(serde_json::Value::Bool).unwrap_or_else(|| serde_json::json!("unknown")),
                    }))
                    .send()
                    .await;
                match reply.and_then(reqwest::Response::error_for_status) {
                    Ok(answer) => {
                        failures = 0;
                        next_report = Instant::now();
                        reported = Instant::now();
                        last_sent = fingerprint;
                        // Older backends send settings only in their PUT reply.
                        // With a revision-aware backend, only the GET updates the settings cache.
                        if !answer.headers().contains_key(PRINTER_REVISION)
                            && let Ok(body) = answer.json::<serde_json::Value>().await
                            && same_pairing(&agent, &config)
                            && body["printers"].is_array()
                            && let Err(error) = agent.set_printers(body["printers"].clone())
                        {
                            tracing::warn!("{error}");
                        }
                    }
                    Err(error) => {
                        failures = failures.saturating_add(1);
                        let delay = status_retry_delay(failures);
                        next_report = Instant::now() + delay;
                        tracing::warn!("could not report printers; retry in {delay:?}: {error}");
                    }
                }
            }
        }
    }
}

/// Job dispatch stays independent of printer scanning and status-report I/O.
/// A slow Winspool driver cannot delay the two-second jobs poll.
pub async fn run(agent: Arc<Agent>) {
    let trying = Arc::new(Mutex::new(HashMap::<String, Trying>::new()));
    let active_printers = agent.active_printers.clone();
    let mut printer_revision = String::new();
    let mut last_pairing = None;

    loop {
        tokio::time::sleep(POLL).await;
        let Some(config) = agent.config.lock().unwrap().clone() else {
            last_pairing = None;
            continue;
        };
        let pairing = (config.api.clone(), config.token.clone());
        if last_pairing.as_ref() != Some(&pairing) {
            last_pairing = Some(pairing);
            printer_revision.clear();
        }
        let url = format!("{}/print-agent", config.api);
        let response = match agent
            .http
            .get(format!("{url}/jobs"))
            .bearer_auth(&config.token)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!("cannot reach Restora: {error}");
                agent.online.store(false, Ordering::Relaxed);
                continue;
            }
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            tracing::warn!("agent authorization removed; reconnect in Restora");
            agent.online.store(false, Ordering::Relaxed);
            agent.unpair();
            crate::local::open_setup();
            continue;
        }
        if !response.status().is_success() {
            agent.online.store(false, Ordering::Relaxed);
            tracing::warn!("cannot fetch print jobs: HTTP {}", response.status());
            continue;
        }
        agent.online.store(true, Ordering::Relaxed);
        // Existing backend jobs response stays an array; only its header announces
        // edited printer assignments. GET the settings only when the revision changes.
        let revision = response
            .headers()
            .get(PRINTER_REVISION)
            .and_then(|header| header.to_str().ok())
            .unwrap_or("")
            .to_string();
        let jobs = match response.json::<Vec<Job>>().await {
            Ok(jobs) => jobs,
            Err(error) => {
                agent.online.store(false, Ordering::Relaxed);
                tracing::warn!("invalid print jobs response: {error}");
                continue;
            }
        };

        for job in oldest_per_printer(jobs) {
            let id = job.id.clone();
            if trying
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(|item| Instant::now() < item.next)
            {
                continue;
            }
            let printer = job.printer.clone();
            if !active_printers.lock().unwrap().insert(printer.clone()) {
                continue;
            }
            let job_agent = agent.clone();
            let job_config = config.clone();
            let job_url = url.clone();
            let job_retries = trying.clone();
            let activity = active_printers.clone();
            tokio::spawn(async move {
                attempt(job_agent, job_config, job_url, job, job_retries).await;
                activity.lock().unwrap().remove(&printer);
            });
        }
        // Dispatch first. A slow settings endpoint must not delay jobs in this response.
        if !revision.is_empty()
            && revision != printer_revision
            && let Ok(answer) = agent
                .http
                .get(format!("{url}/printers"))
                .timeout(Duration::from_secs(1))
                .bearer_auth(&config.token)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
        {
            // Prefer the revision of the settings we actually got (an edit may
            // have landed between the jobs response and this request).
            let fetched_revision = answer
                .headers()
                .get(PRINTER_REVISION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or(&revision)
                .to_owned();
            if let Ok(body) = answer.json::<serde_json::Value>().await
                && same_pairing(&agent, &config)
                && body["printers"].is_array()
            {
                match agent.set_printers(body["printers"].clone()) {
                    Ok(()) => printer_revision = fetched_revision,
                    Err(error) => tracing::warn!("{error}"),
                }
            }
        }
        // Avoid retaining old retry metadata for jobs the server has removed.
        trying
            .lock()
            .unwrap()
            .retain(|_, retry| retry.first.elapsed() < GIVE_UP * 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timed_out_blocking_win32_worker_keeps_exclusive_discovery_permit() {
        // A timeout drops the JoinHandle but not the native worker. A second
        // scan MUST NOT start until the simulated slow driver exits.
        let busy = Arc::new(AtomicBool::new(false));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let permit = DiscoveryPermit::acquire(busy.clone()).expect("first worker acquired");
        let active2 = active.clone();
        let abandoned = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            active2.fetch_add(1, Ordering::AcqRel);
            std::thread::sleep(Duration::from_millis(120));
            active2.fetch_sub(1, Ordering::AcqRel);
        });
        let elapsed = tokio::time::timeout(Duration::from_millis(5), abandoned).await;
        assert!(
            elapsed.is_err(),
            "synthetic slow worker should exceed timeout"
        );
        for _ in 0..300 {
            assert!(DiscoveryPermit::acquire(busy.clone()).is_none());
        }
        let start = Instant::now();
        while busy.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !busy.load(Ordering::Acquire),
            "worker must clear permit at exit"
        );
        assert_eq!(active.load(Ordering::Acquire), 0);
        let again =
            DiscoveryPermit::acquire(busy.clone()).expect("new scan allowed after worker exit");
        drop(again);
        assert!(!busy.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn keeps_late_scan_result_without_waiting_on_the_monitor() {
        let (release, ready) = std::sync::mpsc::channel();
        let mut discovery = Some(tokio::task::spawn_blocking(move || {
            ready.recv().unwrap();
            vec!["Kitchen"]
        }));
        assert!(take_finished(&mut discovery).await.is_none());
        assert!(discovery.is_some());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(result) = take_finished(&mut discovery).await {
                    assert_eq!(result.unwrap(), vec!["Kitchen"]);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(discovery.is_none());
    }

    #[test]
    fn status_backoff_starts_above_job_poll_and_is_bounded() {
        let delays: Vec<_> = (1..=6).map(|n| status_retry_delay(n).as_secs()).collect();
        assert_eq!(delays, [4, 8, 16, 30, 30, 30]);
        assert_eq!(status_retry_delay(u32::MAX), Duration::from_secs(30));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn failing_health_endpoint_backs_off_while_jobs_keep_polling() {
        // The Linux test uses real HTTP against a local fixture. No Windows
        // device calls or requests to a live Restora service are needed.
        use std::sync::atomic::AtomicUsize;
        let reports = Arc::new(Mutex::new(Vec::new()));
        let jobs = Arc::new(AtomicUsize::new(0));
        let writes = reports.clone();
        let reads = jobs.clone();
        let server = axum::Router::new()
            .route(
                "/print-agent/printers",
                axum::routing::put(move || async move {
                    writes.lock().unwrap().push(Instant::now());
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }),
            )
            .route(
                "/print-agent/jobs",
                axum::routing::get(move || async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!([]))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let serving = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let agent = Arc::new(Agent::new());
        *agent.config.lock().unwrap() = Some(Config {
            api,
            token: "fixture-only".into(),
            branch_id: None,
        });
        agent.set_windows_printers(vec![crate::printer_state::WinPrinter {
            name: "Kitchen".into(),
            port: "USB001".into(),
            jobs: 0,
            status: 0,
            attributes: 0,
        }]);

        let reporter = tokio::spawn(monitor_printers(agent.clone()));
        let poller = tokio::spawn(run(agent));
        tokio::time::timeout(Duration::from_secs(13), async {
            loop {
                if reports.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        {
            let timestamps = reports.lock().unwrap();
            assert!(timestamps[1] - timestamps[0] >= Duration::from_secs(4));
        }
        assert!(jobs.load(Ordering::SeqCst) >= 2);
        reporter.abort();
        poller.abort();
        serving.abort();
    }

    #[test]
    fn reporting_revision_ignores_timestamp_but_not_status() {
        use crate::printer_state::{PrinterHealth, PrinterState, Source};
        let names = vec!["Kitchen".to_owned()];
        let status = PrinterHealth {
            system_name: "Kitchen".into(),
            port: "USB001".into(),
            state: PrinterState::Unknown,
            source: Source::Spooler,
            checked_at: 100,
        };
        let first = printer_fingerprint(&names, std::slice::from_ref(&status), None);
        let second = printer_fingerprint(
            &names,
            &[PrinterHealth {
                checked_at: 130,
                ..status.clone()
            }],
            None,
        );
        assert_eq!(first, second);
        assert_ne!(
            first,
            printer_fingerprint(
                &names,
                &[PrinterHealth {
                    port: "USB002".into(),
                    ..status.clone()
                }],
                None
            )
        );
        let third = printer_fingerprint(
            &names,
            &[PrinterHealth {
                state: PrinterState::Offline,
                ..status
            }],
            None,
        );
        assert_ne!(first, third);
        assert_ne!(
            first,
            printer_fingerprint(
                &names,
                &[PrinterHealth {
                    state: PrinterState::Unknown,
                    source: Source::Spooler,
                    system_name: "Kitchen".into(),
                    port: "USB001".into(),
                    checked_at: 100
                }],
                Some(true)
            )
        );
        assert_ne!(
            first,
            printer_fingerprint(
                &names,
                &[PrinterHealth {
                    state: PrinterState::Unknown,
                    source: Source::Spooler,
                    system_name: "Kitchen".into(),
                    port: "USB001".into(),
                    checked_at: 100
                }],
                Some(false)
            )
        );
        assert!(!report_due(&first, &second, Duration::from_secs(30)));
        assert!(!report_due(&first, &second, Duration::from_secs(44)));
        assert!(report_due(&first, &second, Duration::from_secs(45)));
        assert!(report_due(&first, &third, Duration::from_secs(1)));
    }

    #[test]
    fn dispatches_oldest_job_for_each_printer_without_starving_other_printers() {
        let order = serde_json::json!({"dailyToken":"1","type":"takeaway","items":[]});
        let jobs: Vec<Job> = ["Kitchen", "Kitchen", "Receipt", "Bar", "Receipt"]
            .iter()
            .enumerate()
            .map(|(index, printer)| {
                serde_json::from_value(serde_json::json!({
                    "_id": format!("job-{index}"), "printer": printer,
                    "kind": "kitchen", "orderKey": format!("order-{index}"),
                    "width":32, "copies":1, "order": order,
                }))
                .unwrap()
            })
            .collect();
        let chosen = oldest_per_printer(jobs);
        assert_eq!(
            chosen.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
            vec!["job-0", "job-2", "job-3"]
        );
    }
}
