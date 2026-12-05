# iOPAC to Calendar

This service reads library account checkouts from Koha/LMSCloud catalogs and
serves an iCalendar feed of return dates. It combines all configured accounts
into one event per due date. The default Docker image and Compose service use
Rust. The older Python implementation targets the previous iOPAC website and
is not maintained for Koha catalogs.

## Quick Start

Prerequisites: Git and Docker with Compose installed.

1. Clone the repository and enter the project folder.

    ```bash
    git clone https://github.com/Der-Henning/iopac2calendar.git
    cd iopac2calendar
    ```

2. Create `config.yaml`. Quote account numbers and passwords, including numbers
   with leading zeros. Keep this file private; it is excluded from Git and the
   Docker build context.

    ```yaml
    Bibliotheken:
      my-Library:
        URL: https://my-library.lmscloud.net/

    Konten:
      account1:
        Bibliothek: my-Library
        Kundennummer: "123456789"
        Passwort: "replace-me"
      account2:
        Bibliothek: my-Library
        Kundennummer: "987654321"
        Passwort: "replace-me-too"
    ```

3. Build and start the container (also use this command after updating).

    ```bash
    docker compose up -d --build
    ```

4. Subscribe to `http://localhost:8080/iopac.ics` in your calendar application.

For access over the internet, use a reverse proxy with HTTPS and
authentication. The calendar contains reading and account information; protect
`/health` too.

## Configuration

The Rust service accepts command-line options (`--help`) and environment
variables. Compose also reads `.env` for interpolation; the Rust binary itself
does not load `.env`. Set variables under `environment` in `docker-
compose.yml`, or export them when running the binary directly.

| Variable | Default | Purpose |
| --- | --- | --- |
| `PORT` | `8080` | HTTP port |
| `SLEEP_TIME` | `600` | Seconds between account refreshes; must be positive |
| `CONFIG_FILE` | `config.yaml` | Library/account configuration |
| `ICS_PATH` | `/iopac.ics` | Calendar URL path |
| `EVENT_NAME` | `Bücherei Rückgabe` | Event title |
| `ENABLE_ALARM` | `false` | Reminder at 09:00 the day before each due date |
| `TZ` | System timezone | Timezone for alarms; Compose uses `Europe/Berlin` |
| `MAX_STALE_SECONDS` | `0` | Max age; `0` uses max(3 × SLEEP_TIME, 120) |
| `RUST_LOG` | `info` in Docker | Log level (`info`, `debug`, etc.) |
| `IGNORE_SSL` | `false` | Allow invalid library TLS certificates |

`ICS_FILE`, `TIMEOUT`, and `DEBUG` belong to the legacy Python implementation.
The Rust service generates the calendar from memory and uses a 30-second
timeout per HTTP request. Library URLs may omit the trailing slash or specify
the full `/cgi-bin/koha/opac-user.pl` endpoint.

## Failure detection and recovery

Login follows the website's form, including hidden fields, CSRF token and
cookies. Each account has an isolated session. Checkout parsing uses semantic
cell classes and machine-readable due dates, with German/English header
fallbacks for older pages. A missing or malformed table raises an error. Empty
accounts require an authenticated summary with an explicit zero-checkout
state.

A refresh replaces the calendar only when **every account** succeeds. On
network, login or parsing failure, the last complete calendar stays available
and the service retries at the next interval. The cache is in memory: after a
restart, the calendar returns HTTP 503 until the first successful refresh.

`GET /health` returns JSON and HTTP 503 when any account refresh fails, the
last successful refresh is too old, no refresh has succeeded, or the worker
has stopped. It includes the last successful refresh time, age, consecutive
failures, error context and checkout count. Successful refreshes restore HTTP
200 automatically. The calendar response includes `X-Calendar-Stale: true`
when serving cached data after a failure or after it becomes too old.

The Docker health check is enabled by default and uses `/health`:

```bash
docker compose ps
docker compose logs --tail=100 iopac
curl --fail-with-body http://localhost:8080/health
```

Configure your monitoring service (for example Uptime Kuma) to poll `/health`
and alert on non-200 responses. Docker marks a container unhealthy, but its
restart policy does not restart unhealthy containers or send notifications
automatically.

Validate all configured accounts once without starting the server:

```bash
RUST_LOG=info cargo run --locked -- --check
docker compose run --rm --no-deps iopac --check
```

Both commands return a nonzero exit code on failure. They log account aliases
and checkout counts, without logging login passwords or full account pages.

## Automated checks

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Tests cover current and legacy HTML, authentication fields, CSRF/session
cookies, redirects, parallel accounts, parsing changes, legitimate empty
accounts, cached data preservation, health failures, recovery, and calendar
generation. Fixtures are synthetic and contain no real library account data.

GitHub Actions runs regression checks on pull requests, before publishing
Docker images, and daily. Fixture tests detect code regressions; the optional
live check detects changes on the actual library website. To enable the daily
live check:

1. Add repository secret `IOPAC_CONFIG` containing your `config.yaml` contents.
2. Set repository variable `LIVE_CHECK_ENABLED` to `true`.
3. Enable GitHub Actions failure notifications for the repository. You can also
   run **Calendar checks** manually from the Actions tab.

The live check runs once per day; invalid credentials can trigger a library's
account lockout policy, so correct reported login failures promptly. Never
commit credentials or authenticated HTML fixtures.