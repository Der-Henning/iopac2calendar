use anyhow::Result;
use axum::{Json, Router, extract::State, http::HeaderMap, response::IntoResponse, routing};
use chrono::{Local, TimeZone, Utc};
use clap::Parser;
use icalendar::{Alarm, Calendar, Class, Component, Event, EventLike};
use itertools::Itertools;
use log::{debug, error, info};
use reqwest::StatusCode;
use std::str::FromStr;
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::RwLock};
use uuid::Uuid;

use crate::config::IopacConfig;
use crate::iopac::{Iopac, IopacData, Snapshot};

mod config;
mod iopac;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Port to listen on
    #[arg(long, short = 'P', env = "PORT", default_value_t = 8080)]
    port: u16,

    /// Config file path
    #[arg(long, short, env = "CONFIG_FILE", default_value_t = {"config.yaml".to_string()})]
    config: String,

    /// Web path for ics file
    #[arg(long, short, env = "ICS_PATH", default_value_t = {"/iopac.ics".to_string()})]
    path: String,

    /// Sleep time between consecutive iopac checks
    #[arg(long, short, env = "SLEEP_TIME", default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..))]
    sleep_time: u64,

    /// Maximum age of a successful refresh (0 = max(3 * SLEEP_TIME, 120))
    #[arg(long, env = "MAX_STALE_SECONDS", default_value_t = 0)]
    max_stale_seconds: u64,

    /// Fetch and validate all accounts once, then exit (nonzero on failure)
    #[arg(long)]
    check: bool,

    /// iCalendar event name
    #[arg(long, short, env = "EVENT_NAME", default_value_t = {"Bücherei Rückgabe".to_string()})]
    name: String,

    /// Add alarm for iCalendar events
    #[arg(long, short, env = "ENABLE_ALARM", default_value_t = false)]
    alarm: bool,

    ///Ignore SSL Certificates
    #[arg(long, env = "IGNORE_SSL", default_value_t = false)]
    ignore_ssl: bool,

    /// Perform health check on localhost
    #[arg(long, short = 'H')]
    health_check: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logger
    env_logger::builder().format_target(false).init();

    // Read command line arguments and environment variables
    let args = Args::parse();

    // Run health check
    if args.health_check {
        info!("Performing health check");
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}/health", args.port))
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?;
        info!("OK");
        return Ok(());
    }

    // Read config
    let config = IopacConfig::try_new(args.config)?;
    info!(
        "Configured {} account(s) across {} library/libraries",
        config.accounts.len(),
        config.libraries.len()
    );

    // Initialize data storage and iopac connector
    let snapshot = Arc::new(RwLock::new(Snapshot::default()));
    let iopac = Iopac::new(config, snapshot.clone(), args.ignore_ssl);

    // Run update data once and check for errors
    let initial_update = iopac.update_data().await;
    if args.check {
        return initial_update;
    }
    if let Err(error) = initial_update {
        error!("Initial refresh failed: {error:#}");
    }

    // Create background worker that updates the data every x seconds
    let background_task = Arc::new(tokio::spawn(async move {
        polling_task(iopac, args.sleep_time).await
    }));

    // Define routers
    let max_age = Duration::from_secs(if args.max_stale_seconds == 0 {
        args.sleep_time.saturating_mul(3).max(120)
    } else {
        args.max_stale_seconds
    });
    let router = Router::new()
        .route("/health", routing::get(health_check))
        .route(&args.path, routing::get(get_calendar))
        .with_state(AppState {
            snapshot,
            background_task: background_task.clone(),
            name: args.name,
            alarm: args.alarm,
            max_age,
        });

    // Start web-server
    let listener = TcpListener::bind(format!("0.0.0.0:{}", args.port)).await?;
    info!("listening on: {}", listener.local_addr().unwrap());
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Cleanup
    info!("Shutdown");
    background_task.abort();
    Ok(())
}

/// Waits for a shutdown signal:
/// - On Unix: SIGTERM (typical in Docker), SIGINT, or SIGQUIT
/// - Elsewhere: Ctrl+C
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
        let mut sigquit = signal(SignalKind::quit()).expect("failed to install SIGQUIT handler");

        tokio::select! {
            _ = sigterm.recv() => {
                debug!("received SIGTERM");
            }
            _ = sigint.recv() => {
                debug!("received SIGINT");
            }
            _ = sigquit.recv() => {
                debug!("received SIGQUIT");
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
        debug!("received Ctrl+C");
    }
}

#[derive(Clone)]
struct AppState {
    snapshot: Arc<RwLock<Snapshot>>,
    background_task: Arc<tokio::task::JoinHandle<()>>,
    name: String,
    alarm: bool,
    max_age: Duration,
}

// Calender .ics file endpoint handler
async fn get_calendar(State(state): State<AppState>) -> impl IntoResponse {
    // Read data and build ics file
    let guard = state.snapshot.read().await;
    if guard.last_success.is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "No successful library refresh yet",
        )
            .into_response();
    }
    let stale = !guard.healthy(state.max_age) || state.background_task.is_finished();
    let ics = build_calendar(&guard.data, &state.name, state.alarm).to_string();
    drop(guard);

    // Create response
    let mut headers = HeaderMap::new();
    headers.insert("cache-control", "no-store".parse().unwrap());
    headers.insert(
        "x-calendar-stale",
        if stale { "true" } else { "false" }.parse().unwrap(),
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        "text/calendar; charset=utf-8".parse().unwrap(),
    );
    headers.insert(
        reqwest::header::CONTENT_DISPOSITION,
        "attachment; filename=\"iopac.ics\"".parse().unwrap(),
    );
    (StatusCode::OK, headers, ics).into_response()
}

// Health check endpoint handler
// A live worker alone is insufficient: authentication, parsing and freshness must also be healthy.
async fn health_check(State(state): State<AppState>) -> impl IntoResponse {
    let snapshot = state.snapshot.read().await;
    let worker_running = !state.background_task.is_finished();
    let healthy = worker_running && snapshot.healthy(state.max_age);
    #[derive(serde::Serialize)]
    struct Health {
        healthy: bool,
        worker_running: bool,
        last_success: Option<String>,
        age_seconds: Option<u64>,
        consecutive_failures: u64,
        last_error: Option<String>,
        checkouts: usize,
    }
    let body = Health {
        healthy,
        worker_running,
        last_success: snapshot.last_success_at.map(|time| time.to_rfc3339()),
        age_seconds: snapshot.last_success.map(|time| time.elapsed().as_secs()),
        consecutive_failures: snapshot.consecutive_failures,
        last_error: snapshot.last_error.clone(),
        checkouts: snapshot.data.values().map(Vec::len).sum(),
    };
    (
        if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        [("cache-control", "no-store")],
        Json(body),
    )
        .into_response()
}

// Background task that updates iopac data every x seconds
async fn polling_task(iopac: Iopac, sleep_time: u64) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(sleep_time));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // Startup already attempted a refresh.
    loop {
        ticker.tick().await;
        if let Err(error) = iopac.update_data().await {
            error!("{:?}", error)
        }
    }
}

// Generate repeatable uid
fn make_uid(data: &str) -> String {
    let md5 = format!("{:?}", md5::compute(data));
    Uuid::from_str(&md5).unwrap().to_string()
}

// Build ics calendar from iopac data
fn build_calendar(data: &IopacData, event_name: &str, alarm: bool) -> Calendar {
    let mut cal = Calendar::new();
    cal.name("IOPAC");

    // Create a single event for all items with the same return date
    for (return_on, items) in data.iter().sorted_by_key(|(date, _)| *date) {
        let mut event = Event::new();
        event
            .uid(&make_uid(&return_on.to_string()))
            .class(Class::Public)
            .summary(event_name)
            .all_day(*return_on);

        // Aggregate items to list for event body
        let description = items
            .iter()
            .sorted_by_key(|r| (&r.account, &r.title, &r.media_type))
            .map(|r| {
                let reserved = if r.reserved { " RESERVIERT" } else { "" };
                format!("{}: {} [{}]{}", r.account, r.title, r.media_type, reserved)
            })
            .join("\n");
        event.description(&description);

        // Add optional alarm
        if alarm {
            // Calculate local alarm datetime at 09:00 the day before the return date
            let prev_day = return_on.pred_opt().unwrap();
            let alarm_dt = Local
                .from_local_datetime(&prev_day.and_hms_opt(9, 0, 0).unwrap())
                .unwrap()
                .with_timezone(&Utc);
            // Create the alarm for the event
            let alarm = Alarm::display("Reminder", alarm_dt)
                .uid(&make_uid(&(return_on.to_string() + &alarm_dt.to_string())))
                .done();
            event.alarm(alarm);
        }

        // Create and push the Event to the calendar
        cal.push(event.done());
    }

    cal
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState {
            snapshot: Arc::new(RwLock::new(Snapshot::default())),
            background_task: Arc::new(tokio::spawn(std::future::pending())),
            name: "Library returns".into(),
            alarm: true,
            max_age: Duration::from_secs(120),
        }
    }

    #[tokio::test]
    async fn endpoints_distinguish_initial_failure_cached_data_staleness_and_worker_failure() {
        let state = state();
        assert_eq!(
            health_check(State(state.clone()))
                .await
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            get_calendar(State(state.clone()))
                .await
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        {
            let mut snapshot = state.snapshot.write().await;
            snapshot.last_success = Some(std::time::Instant::now());
            snapshot.last_success_at = Some(Utc::now());
            let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
            snapshot.data.insert(
                date,
                vec![iopac::IopacDatum {
                    account: "one".into(),
                    title: "A book".into(),
                    media_type: "Buch".into(),
                    reserved: false,
                }],
            );
        }
        assert_eq!(
            health_check(State(state.clone()))
                .await
                .into_response()
                .status(),
            StatusCode::OK
        );
        let response = get_calendar(State(state.clone())).await.into_response();
        assert_eq!(response.headers()["x-calendar-stale"], "false");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let ics = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(ics.contains("BEGIN:VCALENDAR"));
        assert!(ics.contains("BEGIN:VEVENT"));
        assert!(ics.contains("DTSTART;VALUE=DATE:20261215"));
        assert!(ics.contains("SUMMARY:Library returns"));
        assert!(ics.contains("one: A book [Buch]"));
        assert!(ics.contains("BEGIN:VALARM"));
        state.snapshot.write().await.last_error = Some("Structure changed".into());
        assert_eq!(
            health_check(State(state.clone()))
                .await
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let response = get_calendar(State(state.clone())).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-calendar-stale"], "true");
        {
            let mut snapshot = state.snapshot.write().await;
            snapshot.last_error = None;
            snapshot.last_success = Some(std::time::Instant::now() - Duration::from_secs(121));
        }
        assert_eq!(
            health_check(State(state.clone()))
                .await
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        state.snapshot.write().await.last_success = Some(std::time::Instant::now());
        state.background_task.abort();
        tokio::task::yield_now().await;
        assert_eq!(
            health_check(State(state.clone()))
                .await
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn event_ids_remain_stable_and_items_are_grouped_by_due_date() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let item = iopac::IopacDatum {
            account: "one".into(),
            title: "A book".into(),
            media_type: "Buch".into(),
            reserved: true,
        };
        let mut data = IopacData::from([(date, vec![item.clone(), item])]);
        let calendar = build_calendar(&data, "Returns", false).to_string();
        assert_eq!(calendar.matches("BEGIN:VEVENT").count(), 1);
        assert!(calendar.contains("RESERVIERT"));
        assert!(calendar.contains(&make_uid(&date.to_string())));
        data.get_mut(&date).unwrap().pop();
        let updated = build_calendar(&data, "Returns", false).to_string();
        assert!(updated.contains(&make_uid(&date.to_string())));
        assert!(!updated.contains("BEGIN:VALARM"));
    }
}
