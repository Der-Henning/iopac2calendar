use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use log::info;
use regex::Regex;
use reqwest::{Client, Url};
use scraper::{ElementRef, Html, Selector};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

use crate::config::IopacConfig;

#[derive(Debug, Clone)]
pub struct IopacDatum {
    pub account: String,
    pub title: String,
    pub media_type: String,
    pub reserved: bool,
}

#[derive(Debug)]
struct IopacRow {
    title: String,
    media_type: String,
    return_on: NaiveDate,
    reserved: bool,
}

pub type IopacData = HashMap<NaiveDate, Vec<IopacDatum>>;

#[derive(Default)]
pub struct Snapshot {
    pub data: IopacData,
    pub last_success: Option<Instant>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub consecutive_failures: u64,
}

impl Snapshot {
    pub fn healthy(&self, max_age: Duration) -> bool {
        self.last_error.is_none()
            && self
                .last_success
                .is_some_and(|time| time.elapsed() <= max_age)
    }

    fn record(&mut self, result: Result<IopacData>) -> Result<()> {
        match result {
            Ok(data) => {
                self.data = data;
                self.last_success = Some(Instant::now());
                self.last_success_at = Some(Utc::now());
                self.last_error = None;
                self.consecutive_failures = 0;
                Ok(())
            }
            Err(error) => {
                self.last_error = Some(format!("{error:#}"));
                self.consecutive_failures += 1;
                Err(error)
            }
        }
    }
}

pub struct Iopac {
    config: IopacConfig,
    snapshot: Arc<RwLock<Snapshot>>,
    ignore_ssl: bool,
}

impl Iopac {
    pub fn new(config: IopacConfig, snapshot: Arc<RwLock<Snapshot>>, ignore_ssl: bool) -> Self {
        Self {
            config,
            snapshot,
            ignore_ssl,
        }
    }

    pub async fn update_data(&self) -> Result<()> {
        info!("Updating library accounts ...");
        let results =
            futures::future::join_all(self.config.accounts.iter().map(async |(name, account)| {
                let library = &self.config.libraries[&account.library];
                (
                    name,
                    self.fetch_data(&library.url, &account.user_id, &account.password)
                        .await,
                )
            }))
            .await;

        let mut data = IopacData::new();
        let mut errors = Vec::new();
        for (account, result) in results {
            match result {
                Ok(rows) => {
                    info!("Account {account}: {} checkout(s)", rows.len());
                    for row in rows {
                        data.entry(row.return_on).or_default().push(IopacDatum {
                            account: account.clone(),
                            title: row.title,
                            media_type: row.media_type,
                            reserved: row.reserved,
                        });
                    }
                }
                Err(error) => errors.push(format!("Account {account}: {error:#}")),
            }
        }
        // Publish only a complete, validated refresh. Never erase loans on a failed account.
        let result = if errors.is_empty() {
            Ok(data)
        } else {
            Err(anyhow::anyhow!(errors.join("; ")))
        };
        self.snapshot.write().await.record(result)
    }

    async fn fetch_data(
        &self,
        base_url: &str,
        user_id: &str,
        password: &str,
    ) -> Result<Vec<IopacRow>> {
        // A fresh cookie jar per account and refresh prevents parallel accounts sharing a session.
        let client = Client::builder()
            .cookie_store(true)
            .danger_accept_invalid_certs(self.ignore_ssl)
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("Too many redirects")
                } else if attempt
                    .previous()
                    .first()
                    .is_some_and(|url| url.origin() != attempt.url().origin())
                {
                    attempt.error("Cross-origin redirect refused")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        let url = account_url(base_url)?;
        let response = client
            .get(url)
            .send()
            .await
            .context("Fetching login page")?
            .error_for_status()?;
        let page_url = response.url().clone();
        let text = response.text().await?;
        // Do not retain non-Send HTML nodes over an await.
        let (action, fields) = login_form(&text, &page_url, user_id, password)?;
        let response = client
            .post(action)
            .form(&fields)
            .send()
            .await
            .context("Submitting login form")?
            .error_for_status()?;
        parse_table(&response.text().await?)
    }
}

fn account_url(base: &str) -> Result<Url> {
    let mut url = Url::parse(base).context("Invalid library URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "Library URL must be HTTP(S)"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Library URL must not contain credentials"
    );
    if !url.path().ends_with("/opac-user.pl") {
        if !url.path().ends_with('/') {
            url.set_path(&format!("{}/", url.path()));
        }
        url = url.join("cgi-bin/koha/opac-user.pl")?;
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn selector(css: &str) -> Selector {
    Selector::parse(css).expect("static CSS selector")
}

fn text(element: ElementRef<'_>) -> String {
    element
        .text()
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn login_form(
    html: &str,
    page_url: &Url,
    user_id: &str,
    password: &str,
) -> Result<(Url, HashMap<String, String>)> {
    let html = Html::parse_document(html);
    for form in html.select(&selector("form")) {
        let Some(pass) = form.select(&selector("input[type='password']")).next() else {
            continue;
        };
        let pass_name = pass.value().attr("name").unwrap_or("");
        let user_name = match pass_name {
            "login_password" => "login_userid",
            "password" => "userid",
            _ => continue,
        };
        ensure!(
            form.select(&selector("input"))
                .any(|input| input.value().attr("name") == Some(user_name)),
            "Login username field missing"
        );
        ensure!(
            form.value()
                .attr("method")
                .is_some_and(|m| m.eq_ignore_ascii_case("post")),
            "Login form must use POST"
        );
        let action = page_url.join(form.value().attr("action").unwrap_or(""))?;
        ensure!(
            action.origin() == page_url.origin(),
            "Cross-origin login action refused"
        );
        ensure!(
            action.path().ends_with("/opac-user.pl"),
            "Unexpected login action"
        );
        let mut fields: HashMap<String, String> = form
            .select(&selector("input[type='hidden'][name]"))
            .filter(|input| input.value().attr("name") != Some("logout.x"))
            .map(|input| {
                (
                    input.value().attr("name").unwrap().to_owned(),
                    input.value().attr("value").unwrap_or("").to_owned(),
                )
            })
            .collect();
        fields.insert(user_name.to_owned(), user_id.to_owned());
        fields.insert(pass_name.to_owned(), password.to_owned());
        return Ok((action, fields));
    }
    bail!("Koha login form missing or changed")
}

fn find_and_parse_date(value: &str) -> Result<NaiveDate> {
    for (pattern, format) in [
        (r"\b\d{4}-\d{2}-\d{2}", "%Y-%m-%d"),
        (r"\b\d{2}\.\d{2}\.\d{4}\b", "%d.%m.%Y"),
    ] {
        if let Some(date) = Regex::new(pattern)?.find(value) {
            return NaiveDate::parse_from_str(date.as_str(), format)
                .context("Invalid checkout due date");
        }
    }
    bail!("Checkout due date missing or format changed")
}

fn parse_table(source: &str) -> Result<Vec<IopacRow>> {
    let html = Html::parse_document(source);
    // Hidden modal login forms can also occur on authenticated pages, so use the page identity.
    ensure!(
        html.select(&selector("#opac-auth, body#opac-login-page"))
            .next()
            .is_none(),
        "Login failed or session expired"
    );
    let expected_count = html
        .select(&selector(
            "a[href='#opac-user-checkouts_panel'], a[href='#checkouts']",
        ))
        .next()
        .and_then(|tab| {
            Regex::new(r"\((\d+)\)")
                .unwrap()
                .captures(&text(tab))
                .and_then(|captures| captures[1].parse::<usize>().ok())
        });
    let table = html.select(&selector("table#checkoutst")).next();
    let Some(table) = table else {
        // Missing tables alone never mean zero loans. Require an authenticated summary and an explicit empty state.
        let summary = html.select(&selector("body#opac-user #userdetails")).next();
        if let Some(summary) = summary {
            let empty = expected_count == Some(0)
                || summary
                    .select(&selector(
                        "#opac-user-checkouts, #opac-user-checkouts_panel, #checkouts",
                    ))
                    .any(|panel| {
                        let value = text(panel).to_lowercase();
                        [
                            "you have nothing checked out",
                            "sie haben nichts entliehen",
                            "sie haben nichts ausgeliehen",
                            "sie haben keine ausleihen",
                            "sie haben keine medien entliehen",
                        ]
                        .iter()
                        .any(|message| value.contains(message))
                    });
            if empty && expected_count.is_none_or(|count| count == 0) {
                return Ok(Vec::new());
            }
        }
        bail!("Checkout table missing: authentication failed or website structure changed")
    };
    let headers: Vec<_> = table
        .select(&selector("thead th"))
        .map(|cell| text(cell).to_lowercase())
        .collect();
    let mut rows = Vec::new();
    for (index, row) in table.select(&selector("tbody > tr")).enumerate() {
        let cells: Vec<_> = row.select(&selector("td")).collect();
        let cell = |class: &str, names: &[&str]| -> Option<ElementRef<'_>> {
            row.select(&selector(class)).next().or_else(|| {
                headers
                    .iter()
                    .position(|header| names.contains(&header.as_str()))
                    .and_then(|index| cells.get(index).copied())
            })
        };
        let title_cell =
            cell("td.title", &["titel", "title"]).context("Checkout title column missing")?;
        let title = title_cell
            .select(&selector("a[href*='opac-detail']"))
            .next()
            .map(text)
            .unwrap_or_else(|| text(title_cell));
        ensure!(!title.is_empty(), "Checkout row {} has no title", index + 1);
        let due = cell(
            "td.date_due",
            &["fällig", "rückgabe am", "due", "fällig am"],
        )
        .context("Checkout due date column missing")?;
        let return_on = find_and_parse_date(due.value().attr("data-order").unwrap_or(&text(due)))
            .with_context(|| format!("Checkout row {}", index + 1))?;
        // Koha can disable item-type and renewal columns in library preferences.
        let media_type = cell("td.itype", &["medientyp", "item type"])
            .map(text)
            .unwrap_or_default();
        let renewal = cell("td.renew", &["verlängern", "renew"])
            .map(text)
            .unwrap_or_default()
            .to_lowercase();
        let reserved = row.select(&selector(".no-renew-hold")).next().is_some()
            || ["reserv.", "vorgemerkt", "on hold"]
                .iter()
                .any(|value| renewal.contains(value));
        rows.push(IopacRow {
            title,
            media_type,
            return_on,
            reserved,
        });
    }
    ensure!(
        !rows.is_empty(),
        "Checkout table contains no rows; structure may have changed"
    );
    if let Some(expected) = expected_count {
        ensure!(
            rows.len() == expected,
            "Checkout count mismatch: expected {expected}, parsed {}",
            rows.len()
        );
    }
    Ok(rows)
}

#[derive(Debug)]
pub struct IopacError(pub String);
impl std::error::Error for IopacError {}
impl std::fmt::Display for IopacError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
#[path = "iopac_tests.rs"]
mod tests;
