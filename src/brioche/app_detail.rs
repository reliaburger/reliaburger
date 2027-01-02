//! App detail page rendering.
//!
//! Produces a complete HTML page for a single application, showing
//! instance table, resource charts, streaming logs, deploy history,
//! and environment variable names. Plain values show as `[redacted]` and
//! encrypted ones as `[encrypted]`; only a provider reference, which names
//! where a secret lives rather than the secret, is shown as written.

use super::dashboard::escape_html;
use super::fragments::render_instance_table_fragment;
use super::types::{AppDetailData, ChartConfig, SafeEnvValue};
use super::units::ChartUnit;
use crate::mayo::series;

/// Shared HTML head included by all Brioche pages.
pub(crate) fn render_head(title: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} — Reliaburger</title>
<link rel="stylesheet" href="/ui/static/uplot.min.css">
<link rel="stylesheet" href="/ui/static/brioche.css">
<script src="/ui/static/htmx.min.js"></script>
<script src="/ui/static/uplot.min.js"></script>
<script src="/ui/static/brioche.js"></script>
</head>
<body>
"#,
        title = escape_html(title)
    )
}

/// Render the nav bar.
pub(crate) fn render_nav() -> &'static str {
    r#"<nav>
<span class="brand">Reliaburger</span>
<a href="/">Dashboard</a>
<a href="/ui/gitops">GitOps</a>
<a href="/ui/proposals">Proposals</a>
</nav>
"#
}

/// Render the app detail page as a complete HTML page.
pub fn render_app_detail(data: &AppDetailData) -> String {
    let mut html = String::with_capacity(8192);

    html.push_str(&render_head(&data.app_name));
    html.push_str(render_nav());

    // Header
    html.push_str("<div class=\"detail-header\">\n");
    html.push_str(&format!("<h1>{}</h1>\n", escape_html(&data.app_name)));
    html.push_str(&format!(
        "<div class=\"detail-meta\">\
         <span>Namespace: <strong>{}</strong></span>\
         <span>Status: <strong>{}</strong></span>\
         <span>Ready: <strong>{}/{}</strong></span>\
         </div>\n",
        escape_html(&data.namespace),
        escape_html(&data.state),
        data.instances.iter().filter(|i| i.is_ready()).count(),
        data.desired_instances,
    ));
    if let Some(reason) = &data.blocked {
        html.push_str(&format!(
            "<p class=\"blocked\">{}</p>\n",
            escape_html(reason)
        ));
    }
    for replicas in &data.unseen {
        html.push_str(&format!(
            "<p class=\"unseen\">{}</p>\n",
            escape_html(&replicas.describe())
        ));
    }
    html.push_str("</div>\n");

    // Charts
    if !data.charts.is_empty() {
        html.push_str("<section>\n<h2>Metrics</h2>\n<div class=\"charts-row\">\n");
        for chart in &data.charts {
            render_chart_container(&mut html, chart);
        }
        html.push_str("</div>\n</section>\n");
    }

    // Instance table (HTMX-polled)
    html.push_str("<section>\n<h2>Instances</h2>\n");
    html.push_str(&format!(
        "<div hx-get=\"/ui/fragment/app/{}/{}/instances\" hx-trigger=\"every 5s\" hx-swap=\"innerHTML\">\n",
        escape_html(&data.app_name),
        escape_html(&data.namespace),
    ));
    html.push_str(&render_instance_table_fragment(&data.instances));
    html.push_str("</div>\n</section>\n");

    // Streaming logs
    html.push_str("<section>\n<h2>Logs</h2>\n");
    html.push_str(&format!(
        "<div class=\"log-viewer\" data-log-stream=\"/v1/logs/{}/{}?follow=true\"></div>\n",
        escape_html(&data.app_name),
        escape_html(&data.namespace),
    ));
    html.push_str("</section>\n");

    // Deploy history
    html.push_str("<section>\n<h2>Deploy History</h2>\n");
    for warning in &data.history_warnings {
        html.push_str(&format!(
            "<p class=\"warning\">history incomplete: {}</p>\n",
            escape_html(warning)
        ));
    }
    if data.deploy_history.is_empty() {
        html.push_str("<p class=\"empty\">no deploys</p>\n");
    } else {
        html.push_str(
            "<table>\n<tr><th>Node</th><th>Image</th><th>Result</th><th>Steps</th></tr>\n",
        );
        for entry in &data.deploy_history {
            html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{:?}</td><td>{}/{}</td></tr>\n",
                escape_html(&entry.node),
                escape_html(&entry.row.image),
                entry.row.result,
                entry.row.steps_completed,
                entry.row.steps_total,
            ));
        }
        html.push_str("</table>\n");
    }
    html.push_str("</section>\n");

    // Environment variables
    html.push_str("<section>\n<h2>Environment</h2>\n");
    render_env_table(&mut html, &data.env);
    html.push_str("</section>\n");

    html.push_str("</body>\n</html>\n");
    html
}

/// How far back the app page's charts reach, in seconds.
const APP_CHART_RANGE_SECS: u64 = 15 * 60;

/// The charts on an app's page.
///
/// CPU, memory and CPU throttling always, one line per instance. When the app's own
/// metrics were scraped (`scraped_names`), also a requests-per-second chart
/// from its request counter and a mean latency chart from its duration
/// histogram, when it has them, plus a p99 latency chart when that
/// histogram has buckets (#2848): the tail is where latency problems show.
/// With a p99 chart, the requests chart sits beside it on one row (#2849),
/// and an app with no request counter gets its rate from the histogram's
/// `_count`.
pub fn app_charts(app: &str, namespace: &str, scraped_names: &[String]) -> Vec<ChartConfig> {
    let chart = |name: &str, kind: &str, title: &str, unit: ChartUnit| ChartConfig {
        endpoint: format!("/v1/metrics/app/{app}/{namespace}/chart?name={name}&kind={kind}"),
        title: title.to_string(),
        unit,
        refresh_secs: 10,
        range_secs: APP_CHART_RANGE_SECS,
    };
    let mut charts = vec![
        chart(
            "process_cpu_percent",
            "gauge",
            "CPU Usage",
            ChartUnit::Percent,
        ),
        chart(
            "process_memory_bytes",
            "gauge",
            "Memory Usage",
            ChartUnit::Bytes,
        ),
        // The share of each instance's CFS periods that ran out of CPU
        // quota, from the two stored counters (#2847). Empty for an
        // instance without a cgroup.
        chart(
            crate::mayo::collector::CPU_THROTTLED_PERIODS_METRIC,
            &format!(
                "percent&over={}",
                crate::mayo::collector::CPU_PERIODS_METRIC
            ),
            "CPU Throttled",
            ChartUnit::Percent,
        ),
    ];
    let histogram = series::latency_histogram(scraped_names);
    let requests = request_counter(scraped_names, histogram)
        .map(|counter| chart(&counter, "rate", "Requests/s", ChartUnit::RequestsPerSecond));
    let Some(histogram) = histogram else {
        charts.extend(requests);
        return charts;
    };
    // Prometheus convention puts the base unit last in the name. A
    // histogram in anything but seconds reads as a plain number rather
    // than a duration off by a factor of a thousand.
    let unit = if histogram.ends_with("_seconds") {
        ChartUnit::Seconds
    } else {
        ChartUnit::Number
    };
    let mean = chart(histogram, "mean", "Mean Latency", unit);
    let bucket = format!("{histogram}_bucket");
    if scraped_names.contains(&bucket) {
        // The request rate and p99 share a row, over the same fifteen
        // minutes, so a p99 that climbs with the traffic reads straight
        // across (#2849). The page lays charts out two to a row.
        charts.push(mean);
        charts.extend(requests);
        charts.push(chart(histogram, "quantile&q=0.99", "p99 Latency", unit));
    } else {
        charts.extend(requests);
        charts.push(mean);
    }
    charts
}

/// The counter that best reads as "requests served": `http_requests_total`
/// if the app has it, then any `*_requests_total`, then the latency
/// histogram's `_count` (every request it timed), then the first other
/// counter of the app's own.
fn request_counter(names: &[String], latency_histogram: Option<&str>) -> Option<String> {
    let own_counters = || {
        names.iter().map(String::as_str).filter(|name| {
            name.ends_with("_total")
                && !series::RUNTIME_METRIC_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
    };
    own_counters()
        .find(|name| *name == "http_requests_total")
        .or_else(|| own_counters().find(|name| name.ends_with("_requests_total")))
        .map(str::to_string)
        .or_else(|| latency_histogram.map(|base| format!("{base}_count")))
        .or_else(|| own_counters().next().map(str::to_string))
}

/// Render a chart container with `data-chart-config` for client-side init.
fn render_chart_container(html: &mut String, chart: &ChartConfig) {
    let json = serde_json::to_string(chart).unwrap_or_default();
    html.push_str(&format!(
        "<div class=\"chart-container\">\
         <h3>{}</h3>\
         <div data-chart-config='{}'></div>\
         </div>\n",
        escape_html(&chart.title),
        escape_html(&json),
    ));
}

/// Render the environment variables table with encrypted values masked.
fn render_env_table(html: &mut String, env: &[SafeEnvValue]) {
    if env.is_empty() {
        html.push_str("<p class=\"empty\">no environment variables</p>\n");
        return;
    }
    html.push_str("<table>\n<tr><th>Variable</th><th>Value</th></tr>\n");
    for entry in env {
        let cls = if entry.encrypted {
            " class=\"env-encrypted\""
        } else {
            ""
        };
        html.push_str(&format!(
            "<tr><td>{}</td><td{}>{}</td></tr>\n",
            escape_html(&entry.key),
            cls,
            escape_html(&entry.value),
        ));
    }
    html.push_str("</table>\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::agent::InstanceStatus;

    fn sample_data() -> AppDetailData {
        AppDetailData {
            desired_instances: 2,
            app_name: "web".to_string(),
            namespace: "default".to_string(),
            state: "running".to_string(),
            blocked: None,
            unseen: Vec::new(),
            instances: vec![
                InstanceStatus {
                    exit_code: None,
                    id: "web-1".to_string(),
                    app_name: "web".to_string(),
                    namespace: "default".to_string(),
                    state: "running".to_string(),
                    restart_count: 0,
                    host_port: Some(8080),
                    pid: Some(1234),
                    runtime_unknown: false,
                    status_age_ms: None,
                    age_seconds: None,
                    image: None,
                    data_on_node: false,
                    sidecars: Vec::new(),
                    reason: None,
                    health: None,
                    runtime_state: None,
                },
                InstanceStatus {
                    exit_code: None,
                    id: "web-2".to_string(),
                    app_name: "web".to_string(),
                    namespace: "default".to_string(),
                    state: "running".to_string(),
                    restart_count: 0,
                    host_port: Some(8081),
                    pid: Some(1235),
                    runtime_unknown: false,
                    status_age_ms: None,
                    age_seconds: None,
                    image: None,
                    data_on_node: false,
                    sidecars: Vec::new(),
                    reason: None,
                    health: None,
                    runtime_state: None,
                },
            ],
            env: vec![
                SafeEnvValue {
                    key: "NODE_ENV".to_string(),
                    value: "production".to_string(),
                    encrypted: false,
                },
                SafeEnvValue {
                    key: "DB_URL".to_string(),
                    value: "[encrypted]".to_string(),
                    encrypted: true,
                },
            ],
            deploy_history: vec![],
            history_warnings: vec![],
            charts: vec![ChartConfig {
                endpoint: "/v1/metrics/app/web/default?name=process_cpu_percent".to_string(),
                title: "CPU Usage".to_string(),
                unit: ChartUnit::Percent,
                refresh_secs: 10,
                range_secs: 3600,
            }],
        }
    }

    #[test]
    fn deploy_history_names_each_entrys_node_and_any_missing_member() {
        let mut data = sample_data();
        let at = std::time::SystemTime::UNIX_EPOCH;
        data.deploy_history = vec![crate::bun::cluster_view::NodeTagged {
            node: "node-02".to_string(),
            row: crate::meat::deploy_types::DeployHistoryEntry {
                id: crate::meat::deploy_types::DeployId(1),
                app_id: crate::meat::types::AppId::new("web", "default"),
                image: "web:v2".to_string(),
                result: crate::meat::deploy_types::DeployResult::Completed,
                created_at: at,
                completed_at: at,
                steps_completed: 1,
                steps_total: 1,
                spec: None,
            },
        }];
        data.history_warnings = vec!["node node-03 timed out".to_string()];
        let html = render_app_detail(&data);
        assert!(html.contains("<td>node-02</td><td>web:v2</td>"), "{html}");
        assert!(html.contains("history incomplete: node node-03 timed out"));
    }

    #[test]
    fn hostile_chart_title_cannot_break_out_of_the_single_quoted_attribute() {
        // AUTH8: a chart title carrying an apostrophe lands in a single-quoted
        // `data-chart-config='...'` attribute. It must be escaped so it can't
        // close the attribute and inject an event handler.
        let mut data = sample_data();
        data.charts[0].title = "x' onload='alert(1)".to_string();
        let html = render_app_detail(&data);
        assert!(
            !html.contains("onload='alert"),
            "attribute break-out survived: {html}"
        );
        assert!(html.contains("&#39;"));
    }

    /// #326: the app page says why an over-quota app has no instances.
    /// #2835: the app page says where replicas nobody can see were last.
    #[test]
    fn render_app_detail_names_the_node_an_unknown_replica_was_last_on() {
        let mut data = sample_data();
        data.instances.clear();
        data.state = "unknown".to_string();
        data.unseen = vec![crate::bun::summary::UnseenReplicas {
            node: "gym-3".to_string(),
            replicas: 1,
            since_unix_ms: Some(1_800_000_000_000),
        }];
        let html = render_app_detail(&data);
        assert!(
            html.contains(
                "<p class=\"unseen\">1 replica on gym-3, state unknown since \
                 2027-01-15T08:00:00Z (node unreachable)</p>"
            ),
            "{html}"
        );
        assert!(!render_app_detail(&sample_data()).contains("class=\"unseen\""));
    }

    #[test]
    fn render_app_detail_shows_why_an_app_is_blocked() {
        let mut data = sample_data();
        data.instances.clear();
        data.state = "blocked".to_string();
        data.blocked = Some(
            "Not placed, blocked: namespace \"default\" would exceed CPU quota: 0+1600 > 1000m"
                .to_string(),
        );
        let html = render_app_detail(&data);
        assert!(
            html.contains(
                "Not placed, blocked: namespace &quot;default&quot; would exceed CPU quota: \
                 0+1600 &gt; 1000m"
            ),
            "{html}"
        );
        assert!(!render_app_detail(&sample_data()).contains("Not placed"));
    }

    #[test]
    fn render_app_detail_with_instances() {
        let data = sample_data();
        let html = render_app_detail(&data);
        assert!(html.contains("web-1"));
        assert!(html.contains("web-2"));
        // Two instance rows + 1 header row
        assert_eq!(html.matches("<tr><td>web-").count(), 2);
    }

    #[test]
    fn render_app_detail_escapes_html() {
        let mut data = sample_data();
        data.app_name = "<script>alert(1)</script>".to_string();
        let html = render_app_detail(&data);
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn render_app_detail_masks_encrypted_env() {
        let data = sample_data();
        let html = render_app_detail(&data);
        assert!(html.contains("[encrypted]"));
        assert!(!html.contains("ENC[AGE:"));
        assert!(html.contains("production"));
    }

    #[test]
    fn render_app_detail_has_htmx_polling() {
        let data = sample_data();
        let html = render_app_detail(&data);
        assert!(html.contains("hx-get="));
        assert!(html.contains("hx-trigger=\"every 5s\""));
    }

    #[test]
    fn render_app_detail_has_chart_config() {
        let data = sample_data();
        let html = render_app_detail(&data);
        assert!(html.contains("data-chart-config="));
        assert!(html.contains("CPU Usage"));
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn every_app_gets_cpu_and_memory_charts_per_instance() {
        let charts = app_charts("web", "default", &[]);
        let endpoints: Vec<&str> = charts.iter().map(|c| c.endpoint.as_str()).collect();
        assert_eq!(
            endpoints,
            vec![
                "/v1/metrics/app/web/default/chart?name=process_cpu_percent&kind=gauge",
                "/v1/metrics/app/web/default/chart?name=process_memory_bytes&kind=gauge",
                "/v1/metrics/app/web/default/chart?name=process_cpu_throttled_periods_total\
                 &kind=percent&over=process_cpu_periods_total",
            ]
        );
    }

    #[test]
    fn scraped_apps_add_requests_and_latency_charts() {
        let charts = app_charts(
            "web",
            "default",
            &names(&[
                "go_gc_duration_seconds_count",
                "go_gc_duration_seconds_sum",
                "http_request_duration_seconds_bucket",
                "http_request_duration_seconds_count",
                "http_request_duration_seconds_sum",
                "http_requests_total",
                "process_cpu_seconds_total",
                "up",
            ]),
        );
        let titles: Vec<&str> = charts.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "CPU Usage",
                "Memory Usage",
                "CPU Throttled",
                "Mean Latency",
                "Requests/s",
                "p99 Latency"
            ]
        );
        assert!(
            charts[4]
                .endpoint
                .ends_with("name=http_requests_total&kind=rate")
        );
        assert!(
            charts[3]
                .endpoint
                .ends_with("name=http_request_duration_seconds&kind=mean")
        );
        assert!(
            charts[5]
                .endpoint
                .ends_with("name=http_request_duration_seconds&kind=quantile&q=0.99")
        );
        let units: Vec<ChartUnit> = charts.iter().map(|c| c.unit).collect();
        assert_eq!(
            units,
            vec![
                ChartUnit::Percent,
                ChartUnit::Bytes,
                ChartUnit::Percent,
                ChartUnit::Seconds,
                ChartUnit::RequestsPerSecond,
                ChartUnit::Seconds
            ]
        );
    }

    /// #2849: the request rate sits beside p99 on one row, over the same
    /// range, and an app that counts its requests only in its latency
    /// histogram gets the rate from the histogram's `_count`.
    #[test]
    fn the_request_rate_sits_beside_p99_even_without_a_request_counter() {
        let charts = app_charts(
            "web",
            "default",
            &names(&[
                "http_request_duration_seconds_bucket",
                "http_request_duration_seconds_count",
                "http_request_duration_seconds_sum",
                "jobs_done_total",
            ]),
        );
        let titles: Vec<&str> = charts.iter().map(|c| c.title.as_str()).collect();
        let requests = titles.iter().position(|t| *t == "Requests/s").unwrap();
        let p99 = titles.iter().position(|t| *t == "p99 Latency").unwrap();
        // Two charts to a row: the pair starts a row.
        assert_eq!((requests % 2, p99), (0, requests + 1), "{titles:?}");
        assert!(
            charts[requests]
                .endpoint
                .ends_with("name=http_request_duration_seconds_count&kind=rate"),
            "{}",
            charts[requests].endpoint
        );
        assert_eq!(charts[requests].range_secs, charts[p99].range_secs);
    }

    #[test]
    fn a_latency_histogram_not_in_seconds_reads_as_a_plain_number() {
        let charts = app_charts(
            "web",
            "default",
            &names(&[
                "request_latency_milliseconds_bucket",
                "request_latency_milliseconds_count",
                "request_latency_milliseconds_sum",
            ]),
        );
        let latency = charts.iter().find(|c| c.title == "Mean Latency").unwrap();
        assert_eq!(latency.unit, ChartUnit::Number);
    }

    /// A summary exposes `_sum` and `_count` but no buckets: a mean chart,
    /// and no p99 chart to draw empty.
    #[test]
    fn a_histogram_without_buckets_draws_no_p99_chart() {
        let charts = app_charts(
            "web",
            "default",
            &names(&[
                "http_request_duration_seconds_count",
                "http_request_duration_seconds_sum",
            ]),
        );
        let titles: Vec<&str> = charts.iter().map(|c| c.title.as_str()).collect();
        assert!(titles.contains(&"Mean Latency"), "{titles:?}");
        assert!(!titles.contains(&"p99 Latency"), "{titles:?}");
    }

    #[test]
    fn the_request_chart_falls_back_to_the_apps_own_counter() {
        let charts = app_charts(
            "worker",
            "default",
            &names(&[
                "go_goroutines",
                "process_cpu_seconds_total",
                "jobs_done_total",
            ]),
        );
        assert!(
            charts[3]
                .endpoint
                .contains("name=jobs_done_total&kind=rate")
        );
        assert_eq!(charts.len(), 4, "no histogram, no latency chart");
    }

    #[test]
    fn runtime_counters_alone_draw_no_request_chart() {
        let charts = app_charts(
            "web",
            "default",
            &names(&["go_goroutines", "process_cpu_seconds_total", "up"]),
        );
        assert_eq!(charts.len(), 3);
    }

    #[test]
    fn render_app_detail_has_log_stream() {
        let data = sample_data();
        let html = render_app_detail(&data);
        assert!(html.contains("data-log-stream="));
        assert!(html.contains("/v1/logs/web/default"));
    }

    #[test]
    fn render_app_detail_includes_scripts() {
        let data = sample_data();
        let html = render_app_detail(&data);
        assert!(html.contains("/ui/static/htmx.min.js"));
        assert!(html.contains("/ui/static/uplot.min.js"));
        assert!(html.contains("/ui/static/brioche.js"));
    }
}
