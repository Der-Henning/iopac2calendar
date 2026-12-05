use super::*;

const CURRENT: &str = include_str!("../tests/fixtures/checkouts-current.html");
const LOGIN: &str = include_str!("../tests/fixtures/login-current.html");
const LEGACY: &str = include_str!("../tests/fixtures/checkouts-legacy.html");
const EMPTY: &str = include_str!("../tests/fixtures/checkouts-empty.html");

#[test]
fn parses_current_semantic_cells_and_machine_dates() {
    let rows = parse_table(CURRENT).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title, "Über den Wolken & Meer");
    assert_eq!(rows[0].media_type, "Buch");
    assert_eq!(
        rows[0].return_on,
        NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()
    );
    assert!(rows[0].reserved);
    assert!(!rows[1].reserved);
    assert_eq!(
        rows[1].return_on,
        NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
    );
    // Parsing does not depend on translated headers when semantic classes exist.
    let translated = CURRENT
        .replace("Fällig", "Due date changed")
        .replace("Titel", "New title label");
    assert_eq!(parse_table(&translated).unwrap().len(), 2);
}

#[test]
fn supports_legacy_headers_and_optional_columns() {
    let rows = parse_table(LEGACY).unwrap();
    assert_eq!(rows[0].title, "Legacy title");
    assert!(rows[0].reserved);
    let optional = CURRENT
        .replace("class=\"itype\"", "class=\"disabled\"")
        .replace("<th>Medientyp</th>", "<th>Hidden</th>");
    assert!(parse_table(&optional).unwrap()[0].media_type.is_empty());
    let english = LEGACY
        .replace("Titel", "Title")
        .replace("Fällig", "Due")
        .replace("Medientyp", "Item type")
        .replace("Verlängern", "Renew");
    assert_eq!(parse_table(&english).unwrap().len(), 1);
}

#[test]
fn empty_account_requires_authenticated_explicit_empty_state() {
    assert!(parse_table(EMPTY).unwrap().is_empty());
    let no_count = EMPTY.replace("Ausleihen (0)", "Ausleihen");
    assert!(parse_table(&no_count).unwrap().is_empty());
    assert!(parse_table(&EMPTY.replace("Ausleihen (0)", "Ausleihen (2)")).is_err());
    for source in [
        "",
        "<html>Maintenance</html>",
        LOGIN,
        "<body id='opac-user'><div id='userdetails'>Your summary</div></body>",
        "<div>You have nothing checked out</div>",
        "<table id='checkoutst'><thead><tr><th>Title</th></tr></thead><tbody></tbody></table>",
    ] {
        assert!(
            parse_table(source).is_err(),
            "Unexpected success for {source}"
        );
    }
}

#[test]
fn schema_and_date_changes_fail_instead_of_dropping_rows() {
    for broken in [
        CURRENT.replace("id=\"checkoutst\"", "id=\"new-checkouts\""),
        CURRENT.replace("2026-12-15 23:59:00", "2026-99-15"),
        CURRENT
            .replace("class=\"date_due", "class=\"new_due")
            .replace("Fällig", "Changed"),
        CURRENT.replace("Ausleihen (2)", "Ausleihen (3)"),
        LEGACY.replace("17.12.2026", "17x12x2026"),
    ] {
        assert!(parse_table(&broken).is_err());
    }
}

#[test]
fn login_form_preserves_csrf_and_current_and_legacy_field_names() {
    let url = Url::parse("https://library.example/cgi-bin/koha/opac-user.pl").unwrap();
    let (action, fields) = login_form(LOGIN, &url, "user & +", "pw &=+").unwrap();
    assert_eq!(action, url);
    assert_eq!(fields["csrf_token"], "test-token");
    assert_eq!(fields["login_op"], "cud-login");
    assert_eq!(fields["koha_login_context"], "opac");
    assert_eq!(fields["login_userid"], "user & +");
    assert_eq!(fields["login_password"], "pw &=+");
    assert!(!fields.contains_key("userid"));
    let legacy = LOGIN
        .replace("login_userid", "userid")
        .replace("login_password", "password");
    let (_, fields) = login_form(&legacy, &url, "user", "secret").unwrap();
    assert_eq!(fields["userid"], "user");
    assert_eq!(fields["password"], "secret");
}

#[test]
fn refuses_changed_or_unsafe_login_actions() {
    let url = Url::parse("https://library.example/cgi-bin/koha/opac-user.pl").unwrap();
    for source in [
        LOGIN.replace(
            "action=\"/cgi-bin/koha/opac-user.pl\"",
            "action=\"https://other.example/cgi-bin/koha/opac-user.pl\"",
        ),
        LOGIN.replace("method=\"post\"", "method=\"get\""),
        LOGIN.replace("opac-user.pl", "opac-renew.pl"),
        LOGIN.replace("login_userid", "unknown_user"),
        "<html>Unknown form</html>".into(),
    ] {
        assert!(login_form(&source, &url, "user", "secret").is_err());
    }
}

#[test]
fn constructs_urls_without_requiring_trailing_slash() {
    for base in [
        "https://library.example",
        "https://library.example/",
        "https://library.example/cgi-bin/koha/opac-user.pl",
    ] {
        assert_eq!(
            account_url(base).unwrap().as_str(),
            "https://library.example/cgi-bin/koha/opac-user.pl"
        );
    }
    assert_eq!(
        account_url("https://library.example/catalog")
            .unwrap()
            .path(),
        "/catalog/cgi-bin/koha/opac-user.pl"
    );
    assert!(account_url("file:///tmp/test").is_err());
    assert!(account_url("https://user:secret@library.example").is_err());
}

#[test]
fn failed_refresh_preserves_data_and_health_recovers() {
    let mut snapshot = Snapshot::default();
    assert!(!snapshot.healthy(Duration::from_secs(120)));
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let item = IopacDatum {
        account: "one".into(),
        title: "book".into(),
        media_type: "Buch".into(),
        reserved: false,
    };
    snapshot
        .record(Ok(HashMap::from([(date, vec![item])])))
        .unwrap();
    assert!(snapshot.healthy(Duration::from_secs(120)));
    let last_success = snapshot.last_success;
    assert!(
        snapshot
            .record(Err(anyhow::anyhow!("Account two: structure changed")))
            .is_err()
    );
    assert_eq!(snapshot.data[&date][0].title, "book");
    assert_eq!(snapshot.last_success, last_success);
    assert_eq!(snapshot.consecutive_failures, 1);
    assert!(!snapshot.healthy(Duration::from_secs(120)));
    snapshot.record(Ok(HashMap::new())).unwrap(); // Legitimate zero loans replaces old events.
    assert!(snapshot.data.is_empty());
    assert!(snapshot.last_error.is_none());
    assert_eq!(snapshot.consecutive_failures, 0);
    snapshot.last_success = Some(Instant::now() - Duration::from_secs(121));
    assert!(!snapshot.healthy(Duration::from_secs(120)));
}

#[tokio::test]
async fn http_login_redirect_cookies_and_multi_account_failures() {
    use axum::{
        Form, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Redirect},
        routing::get,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Clone, Default)]
    struct Mock {
        counter: Arc<AtomicUsize>,
        mode: Arc<AtomicUsize>,
    }
    fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers
            .get("cookie")?
            .to_str()
            .ok()?
            .split(';')
            .filter_map(|part| part.trim().split_once('='))
            .find_map(|(key, value)| (key == name).then_some(value))
    }
    async fn get_page(State(mock): State<Mock>, headers: HeaderMap) -> axum::response::Response {
        if let Some(patron) = cookie(&headers, "patron") {
            match mock.mode.load(Ordering::SeqCst) {
                1 if patron == "two" => {
                    return (StatusCode::SERVICE_UNAVAILABLE, "Maintenance").into_response();
                }
                2 => return EMPTY.into_response(),
                3 => return LOGIN.into_response(),
                _ => {}
            }
            return CURRENT
                .replace("Second book", &format!("Book for {patron}"))
                .replace(
                    "Über den Wolken &amp; Meer",
                    &format!("Version {}", mock.mode.load(Ordering::SeqCst)),
                )
                .into_response();
        }
        let nonce = mock.counter.fetch_add(1, Ordering::SeqCst).to_string();
        (
            [("set-cookie", format!("nonce={nonce}; Path=/; HttpOnly"))],
            LOGIN.replace("test-token", &nonce),
        )
            .into_response()
    }
    async fn post_login(
        headers: HeaderMap,
        Form(fields): Form<HashMap<String, String>>,
    ) -> axum::response::Response {
        if cookie(&headers, "nonce") != fields.get("csrf_token").map(String::as_str)
            || fields.get("login_op").map(String::as_str) != Some("cud-login")
            || fields.get("koha_login_context").map(String::as_str) != Some("opac")
            || fields.get("login_password").map(String::as_str) != Some("pw &=+")
        {
            return (StatusCode::FORBIDDEN, "Invalid login form or session").into_response();
        }
        (
            [(
                "set-cookie",
                format!("patron={}; Path=/; HttpOnly", fields["login_userid"]),
            )],
            Redirect::to("/cgi-bin/koha/opac-user.pl"),
        )
            .into_response()
    }
    let mock = Mock::default();
    let router = Router::new()
        .route("/cgi-bin/koha/opac-user.pl", get(get_page).post(post_login))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = IopacConfig {
        libraries: HashMap::from([("library".into(), crate::config::Library { url })]),
        accounts: ["one", "two"]
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    crate::config::Account {
                        library: "library".into(),
                        user_id: name.into(),
                        password: "pw &=+".into(),
                    },
                )
            })
            .collect(),
    };
    let snapshot = Arc::new(RwLock::new(Snapshot::default()));
    let iopac = Iopac::new(config, snapshot.clone(), false);
    iopac.update_data().await.unwrap();
    {
        let guard = snapshot.read().await;
        let items: Vec<_> = guard.data.values().flatten().collect();
        assert_eq!(items.len(), 4);
        assert!(
            items
                .iter()
                .any(|item| item.account == "one" && item.title == "Book for one")
        );
        assert!(
            items
                .iter()
                .any(|item| item.account == "two" && item.title == "Book for two")
        );
    }
    mock.mode.store(1, Ordering::SeqCst);
    assert!(iopac.update_data().await.is_err());
    {
        let guard = snapshot.read().await;
        assert!(!guard.healthy(Duration::from_secs(120)));
        assert!(guard.last_error.as_ref().unwrap().contains("Account two"));
        assert_eq!(guard.data.values().map(Vec::len).sum::<usize>(), 4);
        assert!(
            !guard
                .data
                .values()
                .flatten()
                .any(|item| item.title == "Version 1")
        );
    }
    mock.mode.store(3, Ordering::SeqCst);
    assert!(iopac.update_data().await.is_err());
    assert_eq!(
        snapshot
            .read()
            .await
            .data
            .values()
            .map(Vec::len)
            .sum::<usize>(),
        4
    );
    assert_eq!(snapshot.read().await.consecutive_failures, 2);
    mock.mode.store(2, Ordering::SeqCst);
    iopac.update_data().await.unwrap();
    assert!(snapshot.read().await.data.is_empty());
    assert!(snapshot.read().await.healthy(Duration::from_secs(120)));
    server.abort();
}
