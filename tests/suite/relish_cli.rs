//! Black-box contracts for the compiled `relish` executable.
//!
//! Parser unit tests are useful, but they cannot catch broken exit codes,
//! stdout/stderr routing, or a binary that was wired to the wrong handler.

use crate::isolated_relish::relish_command;
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    relish_command(home.path()).args(args).output().unwrap()
}

#[test]
fn version_reports_the_compiled_binary() {
    let output = run(&["--version"]);
    assert!(output.status.success());
    let version = env!("CARGO_PKG_VERSION");
    let expected = match reliaburger::upgrade::version::build_commit() {
        Some(commit) => format!("relish {version} ({})\n", &commit[..7]),
        None => format!("relish {version}\n"),
    };
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    assert!(output.stderr.is_empty());
}

/// #2683: a CPU fault lowers the app's `cpu.max`, so the app gets less CPU.
/// Help that says it "consumes" CPU sends anyone testing an autoscaler the
/// wrong way: the autoscaler sees less usage, not more.
#[test]
fn fault_cpu_help_says_it_caps_the_apps_cpu() {
    let output = run(&["fault", "cpu", "--help"]);
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("Cap a service's CPU"), "{help}");
    assert!(!help.to_lowercase().contains("consum"), "{help}");
}

/// Run `relish` the way an agent's shell does: no terminal on stdin or
/// stdout. Gives up after 20 s, so a reader that hangs fails the test
/// instead of the run.
fn run_without_a_terminal(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut child = relish_command(home.path())
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("relish {args:?} hung without a terminal");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

/// #1569: the TUI and the two readers are full-screen. From an agent's shell
/// they used to error obscurely or hang; now they stop at once and say what
/// to run instead.
#[test]
fn full_screen_commands_fail_fast_without_a_terminal() {
    for (args, hint) in [
        (&[][..], "relish agent guide"),
        (&["tui"], "relish agent guide"),
        (&["manual"], "relish agent manual"),
        (&["manual", "tour"], "relish agent manual"),
        (&["source"], "relish agent source"),
        (&["source", "ebpf"], "relish agent source"),
    ] {
        let output = run_without_a_terminal(args);
        assert_eq!(output.status.code(), Some(1), "relish {args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("needs a terminal"),
            "relish {args:?}: {stderr}"
        );
        assert!(stderr.contains(hint), "relish {args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "relish {args:?}");
    }
}

/// `relish exec web` with no command used to reach the node, which
/// answered with its wire-level JSON: `API error (status 400):
/// {"error":"no command to run: add one or more `command` parameters"}`.
/// It's a usage error, caught before anything is sent.
#[test]
fn exec_without_a_command_is_a_usage_error() {
    let output = run(&["--endpoint", "http://127.0.0.1:1", "exec", "web"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("<COMMAND>"), "{stderr}");
    assert!(!stderr.contains("API error"), "{stderr}");
}

#[test]
fn invalid_output_format_exits_with_clap_error() {
    let output = run(&["--output", "xml", "status"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid value 'xml'"));
}

#[test]
fn apply_dry_run_succeeds_without_an_agent() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("app.toml");
    std::fs::write(
        &config,
        r#"
[app.web]
script = "exec true"
"#,
    )
    .unwrap();

    let output = relish_command(&dir.path().join("home"))
        .arg("apply")
        .arg(&config)
        .arg("--dry-run")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("web"), "{stdout}");
    assert!(stdout.contains("dry run"), "{stdout}");
    assert!(output.stderr.is_empty());
}

/// #2858: `relish apply -f -` reads the manifest from standard input, and
/// plans exactly what `-f FILE` plans for the same text.
#[test]
fn apply_from_stdin_matches_apply_from_a_file() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let manifest = "[app.web]\nscript = \"exec true\"\nreplicas = 2\n";
    let config = dir.path().join("app.toml");
    std::fs::write(&config, manifest).unwrap();

    let from_file = relish_command(&dir.path().join("home"))
        .args(["apply", "-f"])
        .arg(&config)
        .args(["--dry-run", "-o", "json"])
        .output()
        .unwrap();
    assert!(
        from_file.status.success(),
        "{}",
        String::from_utf8_lossy(&from_file.stderr)
    );

    let mut child = relish_command(&dir.path().join("home"))
        .args(["apply", "-f", "-", "--dry-run", "-o", "json"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(manifest.as_bytes())
        .unwrap();
    let from_stdin = child.wait_with_output().unwrap();
    assert!(
        from_stdin.status.success(),
        "{}",
        String::from_utf8_lossy(&from_stdin.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&from_stdin.stdout),
        String::from_utf8_lossy(&from_file.stdout)
    );
    assert!(String::from_utf8_lossy(&from_stdin.stdout).contains("web"));

    // An empty pipe is refused, not an apply of nothing.
    let empty = relish_command(&dir.path().join("home"))
        .args(["apply", "-f", "-", "--dry-run"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(empty.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("nothing arrived"),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
}

#[test]
fn missing_apply_file_exits_nonzero_and_uses_stderr() {
    let output = run(&["apply", "/definitely/missing/reliaburger.toml", "--dry-run"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));
}

#[test]
fn endpoint_environment_rejects_remote_plaintext_before_dispatch() {
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .arg("status")
        .env("RELIABURGER_ENDPOINT", "http://192.0.2.10:9117")
        .env_remove("RELIABURGER_TOKEN")
        .env_remove("RELIABURGER_CA_CERT")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must use HTTPS"));
}

/// #1695: the MCPB bundle passes its optional endpoint setting as
/// `RELIABURGER_ENDPOINT`, empty when the user left it blank. Blank means
/// "use the current context", not "an invalid URL".
#[test]
fn blank_endpoint_environment_falls_back_to_the_current_context() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .arg("status")
        .env("RELIABURGER_HOME", home.path())
        .env("RELIABURGER_ENDPOINT", "  ")
        .env("RELIABURGER_TOKEN", "")
        .env_remove("RELIABURGER_CA_CERT")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("invalid endpoint URL"), "{stderr}");
    assert!(!stderr.contains("endpoint URL must"), "{stderr}");
}

/// #1695: a blank `RELIABURGER_TOKEN` sends no bearer at all, the same as
/// an unset one, rather than an empty `Bearer ` header.
#[tokio::test]
async fn blank_token_environment_sends_no_bearer() {
    use axum::{Router, http::HeaderMap};
    use std::sync::{Arc, Mutex};

    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let record = seen.clone();
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let record = record.clone();
        async move {
            record.lock().unwrap().push(
                headers
                    .get(axum::http::header::AUTHORIZATION)
                    .map(|value| value.to_str().unwrap_or("<binary>").to_string()),
            );
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Pay `relish`'s first launch before the 60 s bound starts (#1149).
    crate::bun_process::first_launch_binaries();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_relish"))
            .arg("status")
            .env("RELIABURGER_ENDPOINT", &endpoint)
            .env("RELIABURGER_TOKEN", " ")
            .env_remove("RELIABURGER_CA_CERT")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    let _ = server.await;

    let seen = seen.lock().unwrap();
    assert!(
        !seen.is_empty(),
        "relish never reached the stub: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(seen.iter().all(Option::is_none), "{seen:?}");
}

#[test]
fn offline_log_export_refuses_an_unreadable_checkpoint_before_upload() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let dest = dir.path().join("dest");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("logs.parquet"), b"exported bytes").unwrap();
    std::fs::create_dir(source.join("_export_checkpoint.json")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .args(["logs-export", "--source"])
        .arg(&source)
        .arg("--dest")
        .arg(&dest)
        .env("RELIABURGER_HOME", dir.path().join("home"))
        .env_remove("RELIABURGER_ENDPOINT")
        .env_remove("RELIABURGER_TOKEN")
        .env_remove("RELIABURGER_CA_CERT")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        std::fs::read(source.join("logs.parquet")).unwrap(),
        b"exported bytes"
    );
    assert!(
        !dest.exists(),
        "invalid checkpoint must be refused before upload"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("checkpoint"));
    assert!(
        output.stdout.is_empty(),
        "must not report a complete successful export"
    );
}

#[test]
fn offline_log_export_persists_progress_between_runs() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("logs.parquet"), b"exported bytes").unwrap();
    for expected in ["exported 1 file(s)", "no new files to export"] {
        let output = Command::new(env!("CARGO_BIN_EXE_relish"))
            .args(["logs-export", "--source"])
            .arg(&source)
            .arg("--dest")
            .arg(dir.path().join("dest"))
            .env("RELIABURGER_HOME", dir.path().join("home"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }
}

#[cfg(unix)]
#[test]
fn offline_log_export_rejects_a_non_utf8_destination() {
    use std::os::unix::ffi::OsStringExt;
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .args(["logs-export", "--source"])
        .arg(dir.path())
        .arg("--dest")
        .arg(std::ffi::OsString::from_vec(vec![0xff]))
        .env("RELIABURGER_HOME", dir.path().join("home"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("UTF-8"));
}

#[test]
fn offline_log_export_rejects_a_missing_source() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .args(["logs-export", "--source"])
        .arg(dir.path().join("missing"))
        .arg("--dest")
        .arg(dir.path().join("dest"))
        .env("RELIABURGER_HOME", dir.path().join("home"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn cancel_deploy_waits_for_terminal_evidence_and_refuses_unknown_success() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    for outcome in ["cancelled", "unknown"] {
        let accepted = serde_json::json!({
            "id": "deploy-test", "phase": "deploying_apps", "outcome": null,
            "started_at": 1, "phase_changed_at": 1, "finished_at": null,
            "cancellation_requested_at": 2, "targets": [], "current_target": null,
            "message": "cancellation requested",
        });
        let mut finished = accepted.clone();
        finished["phase"] = "finished".into();
        finished["outcome"] = outcome.into();
        finished["finished_at"] = 3.into();
        finished["message"] = "worker finished".into();
        let app = Router::new()
            .route(
                "/v1/deploys/operations/deploy-test/cancel",
                post(move || async move { (axum::http::StatusCode::ACCEPTED, Json(accepted)) }),
            )
            .route(
                "/v1/deploys/operations",
                get(move || async move {
                    Json(serde_json::json!({"active_deploys": [], "history": [finished]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Pay `relish`'s first launch before the 60 s bound starts (#1149).
        crate::bun_process::first_launch_binaries();
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_relish"))
                .args(["--output", "json", "cancel-deploy", "deploy-test"])
                .env("RELIABURGER_ENDPOINT", endpoint)
                .env_remove("RELIABURGER_TOKEN")
                .env_remove("RELIABURGER_CA_CERT")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        let _ = server.await;
        assert_eq!(
            output.status.success(),
            outcome == "cancelled",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let record: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(record["outcome"], outcome);
        assert_eq!(record["phase"], "finished");
    }
}

/// #697: `relish image delete repo:tag` finds the registry through the
/// agent's capabilities and sends the OCI tag deletion there.
#[tokio::test]
async fn image_delete_parses_repo_and_tag() {
    use axum::{
        Json, Router,
        extract::{OriginalUri, State},
        routing::{delete, get},
    };
    use std::sync::{Arc, Mutex};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut capabilities = reliaburger::bun::capabilities::ClusterCapabilities::default();
    capabilities.service_endpoints.registry = Some(endpoint.clone());
    let deleted: Arc<Mutex<Vec<String>>> = Arc::default();
    let app =
        Router::new()
            .route(
                "/v1/capabilities",
                get(move || async move { Json(capabilities) }),
            )
            .route(
                "/v2/{*rest}",
                delete(
                    |State(deleted): State<Arc<Mutex<Vec<String>>>>,
                     OriginalUri(uri): OriginalUri| async move {
                        deleted.lock().unwrap().push(uri.path().to_string());
                        axum::http::StatusCode::ACCEPTED
                    },
                ),
            )
            .with_state(deleted.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Pay `relish`'s first launch before the 60 s bound starts (#1149).
    crate::bun_process::first_launch_binaries();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_relish"))
            .args(["image", "delete", "localhost:5050/team/web:v1"])
            .env("RELIABURGER_ENDPOINT", &endpoint)
            .env_remove("RELIABURGER_TOKEN")
            .env_remove("RELIABURGER_CA_CERT")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    let _ = server.await;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        *deleted.lock().unwrap(),
        vec!["/v2/team/web/manifests/v1".to_string()]
    );
    // A bare name is refused before anything is sent.
    let refused = run(&[
        "--endpoint",
        "http://127.0.0.1:1",
        "images",
        "delete",
        "web",
    ]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("repository:tag"));
}

#[test]
fn job_rerun_rejects_non_job_manifests_before_contacting_the_agent() {
    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("apps.toml");
    std::fs::write(&manifest, "[app.web]\nimage = 'test:v1'\n").unwrap();
    let output = run(&[
        "--endpoint",
        "http://127.0.0.1:1",
        "apply",
        manifest.to_str().unwrap(),
        "--rerun-jobs",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("only non-scheduled jobs"));
}

/// Z1.4: `relish apply -f app.yaml` imports Kubernetes YAML in memory,
/// prints the migration report to stderr and applies the converted
/// config to the agent.
#[cfg(feature = "kubernetes")]
#[tokio::test]
async fn apply_file_flag_applies_kubernetes_yaml_to_the_agent() {
    use axum::{
        Router,
        routing::{get, post},
    };
    let applied = std::sync::Arc::new(tokio::sync::Mutex::new(None::<String>));
    let captured = applied.clone();
    let complete = serde_json::json!({
        "type": "Complete", "created": 2, "instances": ["default__web-0", "default__web-1"],
    });
    let app = Router::new()
        .route(
            "/v1/health",
            get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/v1/apply",
            post(move |body: String| {
                let captured = captured.clone();
                let complete = complete.clone();
                async move {
                    *captured.lock().await = Some(body);
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {complete}\n\n"),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("web.yaml");
    std::fs::write(
        &manifest,
        r#"apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
spec:
  replicas: 2
  template:
    spec:
      containers:
      - name: web
        image: nginx:1
        args: ["-g", "daemon off;"]
        ports:
        - containerPort: 80
---
apiVersion: v1
kind: Service
metadata:
  name: web
spec:
  ports:
  - port: 8080
    targetPort: 80
"#,
    )
    .unwrap();

    // Pay `relish`'s first launch before the 60 s bound starts (#1149).
    crate::bun_process::first_launch_binaries();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_relish"))
            .args(["apply", "-f", manifest.to_str().unwrap()])
            .env("RELIABURGER_ENDPOINT", &endpoint)
            .env_remove("RELIABURGER_TOKEN")
            .env_remove("RELIABURGER_CA_CERT")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    let _ = server.await;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("deployed 2 instance(s)"));
    assert!(stderr.contains("Deployment/web → [app.web]"), "{stderr}");
    assert!(
        stderr.contains("port 8080 forwards to container port 80"),
        "the migration report must reach the operator: {stderr}"
    );

    let body = applied
        .lock()
        .await
        .clone()
        .expect("agent received the apply");
    let config = reliaburger::config::Config::parse(&body).unwrap();
    let web = &config.app["web"];
    assert_eq!(web.image.as_deref(), Some("nginx:1"));
    assert_eq!(web.args, ["-g", "daemon off;"]);
    assert_eq!(web.port, Some(80));
    assert_eq!(web.replicas, reliaburger::config::Replicas::Fixed(2));
}

/// #703: `--strict` is sold as a CI gate, so a dropped resource must fail it
/// as surely as an approximated one.
#[cfg(feature = "kubernetes")]
#[test]
fn import_strict_fails_when_a_resource_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("dropped.yaml");
    std::fs::write(
        &manifest,
        r#"
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: deny-all
spec:
  podSelector: {}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: data
spec:
  accessModes: ["ReadWriteOnce"]
"#,
    )
    .unwrap();
    let path = manifest.to_str().unwrap();

    let lenient = run(&["import", "-f", path]);
    assert!(
        lenient.status.success(),
        "{}",
        String::from_utf8_lossy(&lenient.stderr)
    );

    let strict = run(&["import", "--strict", "-f", path]);
    assert_eq!(strict.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(stderr.contains("NetworkPolicy/deny-all"), "{stderr}");
    assert!(stderr.contains("2 dropped"), "{stderr}");
}

#[cfg(feature = "kubernetes")]
#[test]
fn import_strict_fails_on_image_pull_secrets() {
    // A Deployment from a private registry imported with an empty report,
    // so a CI gate on `--strict` passed it (#2461).
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("private.yaml");
    std::fs::write(
        &manifest,
        r#"
apiVersion: apps/v1
kind: Deployment
metadata:
  name: api
spec:
  selector:
    matchLabels: {app: api}
  template:
    metadata:
      labels: {app: api}
    spec:
      imagePullSecrets:
      - name: regcred
      containers:
      - name: api
        image: registry.example.com/team/api:1.4
"#,
    )
    .unwrap();
    let strict = run(&["import", "--strict", "-f", manifest.to_str().unwrap()]);
    assert_eq!(strict.status.code(), Some(1));
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&strict.stdout),
        String::from_utf8_lossy(&strict.stderr)
    );
    assert!(output.contains("imagePullSecrets"), "{output}");
}

#[cfg(feature = "kubernetes")]
#[test]
fn import_strict_passes_a_manifest_that_converts_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("clean.yaml");
    std::fs::write(
        &manifest,
        r#"
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
spec:
  template:
    metadata:
      labels:
        app: web
    spec:
      containers:
      - name: web
        image: web:v1
        ports:
        - containerPort: 8080
---
apiVersion: v1
kind: Service
metadata:
  name: web
spec:
  selector:
    app: web
  ports:
  - port: 8080
"#,
    )
    .unwrap();
    let output = run(&["import", "--strict", "-f", manifest.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("[app.web]"));
}

/// #2110: `relish import` reads a Compose file by its `services:` key, prints
/// TOML that `relish apply` accepts, and reports the rest on stderr.
#[cfg(feature = "kubernetes")]
#[test]
fn import_reads_a_compose_file() {
    let dir = tempfile::tempdir().unwrap();
    let compose = dir.path().join("compose.yaml");
    std::fs::write(
        &compose,
        r#"
services:
  web:
    image: nginx:1.27
    ports: ["8080:80"]
    cap_add: [NET_ADMIN]
"#,
    )
    .unwrap();
    let path = compose.to_str().unwrap();

    let output = run(&["import", "-f", path]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let toml = String::from_utf8_lossy(&output.stdout);
    let config = reliaburger::config::Config::parse(&toml).unwrap();
    assert_eq!(config.app["web"].port, Some(80));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("service/web → [app.web]"), "{stderr}");
    assert!(stderr.contains("service/web cap_add"), "{stderr}");

    let strict = run(&["import", "--strict", "-f", path]);
    assert_eq!(strict.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(stderr.contains("1 dropped"), "{stderr}");
}

/// Compose merges override files in its own order, so `relish import` takes
/// one Compose file at a time, and never beside Kubernetes YAML.
#[cfg(feature = "kubernetes")]
#[test]
fn import_refuses_a_compose_file_beside_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let compose = dir.path().join("compose.yaml");
    std::fs::write(&compose, "services:\n  web:\n    image: nginx:1.27\n").unwrap();
    let service = dir.path().join("service.yaml");
    std::fs::write(
        &service,
        "apiVersion: v1\nkind: Service\nmetadata:\n  name: web\n",
    )
    .unwrap();

    let output = run(&[
        "import",
        "-f",
        compose.to_str().unwrap(),
        "-f",
        service.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("one Compose file at a time"), "{stderr}");
}

/// #2110: someone arriving from Compose tries `relish lint compose.yaml`
/// (or `apply`) first, and hears about `relish import`, not a TOML error.
#[cfg(feature = "kubernetes")]
#[test]
fn lint_of_a_compose_file_says_to_import_it() {
    let dir = tempfile::tempdir().unwrap();
    let compose = dir.path().join("compose.yaml");
    std::fs::write(
        &compose,
        "name: shop\nservices:\n  web:\n    image: nginx:1.27\n",
    )
    .unwrap();

    let output = run(&["lint", compose.to_str().unwrap()]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Docker Compose file"), "{stderr}");
    assert!(stderr.contains("relish import -f FILE"), "{stderr}");
}

/// A file `relish import` can't read is named in the error.
#[cfg(feature = "kubernetes")]
#[test]
fn import_names_a_file_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("compose.yaml");
    let output = run(&["import", "-f", missing.to_str().unwrap()]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(missing.to_str().unwrap()), "{stderr}");
}

/// `secret encrypt` with something that isn't an age public key says which
/// flag is wrong and where the key comes from.
#[test]
fn secret_encrypt_with_a_bad_public_key_names_the_flag() {
    let output = run(&["secret", "encrypt", "--pubkey", "", "value"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid --pubkey value"), "{stderr}");
    assert!(stderr.contains("relish secret pubkey"), "{stderr}");
    assert!(!stderr.contains("cluster initialisation"), "{stderr}");
}

/// #1132: `export --strict` is the same CI gate as `import --strict`: a job
/// whose egress rules Kubernetes can't carry must fail it, and the error says
/// how many lines of each kind the report has.
#[cfg(feature = "kubernetes")]
#[test]
fn export_strict_fails_when_a_field_is_not_exported() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("job.toml");
    std::fs::write(
        &config,
        r#"
[job.fetch]
image = "fetcher:v1"

[job.fetch.egress]
allow = ["api.example.com:443"]
"#,
    )
    .unwrap();
    let path = config.to_str().unwrap();

    let lenient = run(&["export", "-f", path]);
    assert!(
        lenient.status.success(),
        "{}",
        String::from_utf8_lossy(&lenient.stderr)
    );
    assert!(String::from_utf8_lossy(&lenient.stderr).contains("[job.fetch.egress]"));

    let strict = run(&["export", "--strict", "-f", path]);
    assert_eq!(strict.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(stderr.contains("[job.fetch.egress]"), "{stderr}");
    assert!(stderr.contains("1 unsupported"), "{stderr}");
}

#[cfg(feature = "kubernetes")]
#[test]
fn export_strict_passes_a_config_that_exports_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("cron.toml");
    std::fs::write(
        &config,
        "[job.cleanup]\nimage = \"cleanup:v1\"\nschedule = \"0 3 * * *\"\noverlap = \"allow\"\n",
    )
    .unwrap();
    let output = run(&["export", "--strict", "-f", config.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("concurrencyPolicy: Allow"));
}

/// #703: exporting used to keep `command` only, so Redis came back without
/// `--maxmemory 64mb --save "" --appendonly no`.
#[cfg(feature = "kubernetes")]
#[test]
fn podinfo_import_then_export_round_trips_args() {
    let podinfo = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/kubernetes/podinfo.yaml"
    );
    let imported = run(&["import", "-f", podinfo]);
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("podinfo.toml");
    std::fs::write(&toml, &imported.stdout).unwrap();

    let exported = run(&["export", "-f", toml.to_str().unwrap()]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let yaml = String::from_utf8_lossy(&exported.stdout);
    let redis = yaml
        .split("\n---\n")
        .filter_map(|document| yaml_serde::from_str::<yaml_serde::Value>(document).ok())
        .find(|document| {
            document["kind"].as_str() == Some("Deployment")
                && document["metadata"]["name"].as_str() == Some("redis")
        })
        .unwrap_or_else(|| panic!("no redis Deployment in:\n{yaml}"));
    let args: Vec<&str> = redis["spec"]["template"]["spec"]["containers"][0]["args"]
        .as_sequence()
        .unwrap_or_else(|| panic!("redis lost its args:\n{yaml}"))
        .iter()
        .filter_map(|arg| arg.as_str())
        .collect();
    assert_eq!(
        args,
        [
            "redis-server",
            "--maxmemory",
            "64mb",
            "--maxmemory-policy",
            "allkeys-lru",
            "--save",
            "",
            "--appendonly",
            "no",
        ]
    );
}

#[test]
fn apply_refuses_plain_http_manifest_urls() {
    let output = run(&["apply", "-f", "http://example.com/app.yaml", "--dry-run"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("only https:// URLs are accepted"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn directory_compile_refuses_partial_output_when_an_input_is_invalid() {
    for invalid_file in ["bad.toml", "_defaults.toml"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("good.toml"),
            "[app.web]\nimage = \"web:1\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(invalid_file), "this is not valid TOML [[[").unwrap();
        let output = run(&["compile", dir.path().to_str().unwrap()]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            output.stdout.is_empty(),
            "partial manifest escaped on stdout"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(invalid_file));
    }
}

/// Submit `jobs` (TOML) with the compiled `relish batch` against `endpoint`
/// and return the admitted batch id, checking the key went to stderr.
async fn relish_batch(endpoint: &str, jobs: &str) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.toml");
    std::fs::write(&path, jobs).unwrap();
    let endpoint = endpoint.to_string();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_relish"))
            .arg("batch")
            .arg(&path)
            .env("RELIABURGER_ENDPOINT", endpoint)
            .env_remove("RELIABURGER_TOKEN")
            .env_remove("RELIABURGER_CA_CERT")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.contains("--idempotency-key"), "{stderr}");
    stdout
        .split_whitespace()
        .nth(1)
        .and_then(|word| word.parse().ok())
        .unwrap_or_else(|| panic!("no batch id in {stdout:?}"))
}

/// A TOML job's `task_timeout_secs` reaches the cluster: `relish batch`
/// submits jobs that would sleep for a minute, and the cluster stops each
/// after one second instead of letting it run for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hung_toml_job_times_out() {
    let harness = crate::batch::Harness::start().await;
    // The command sleeps ten minutes, so the 50 s bound below tells a
    // timeout from a wait with room for a busy host's slow `relish` (#2955).
    let hang = "runtime = \"process\"\nexec = \"/bin/sleep\"\ncommand = [\"600\"]\ntask_timeout_secs = 1\nmax_attempts = 1\n";
    // The elapsed-time check below times the jobs, not `relish`'s first
    // launch, so pay that before the clock starts (#1149).
    crate::bun_process::first_launch_binaries();
    let started = std::time::Instant::now();

    // A job that is safe to repeat counts the timeout as a failed attempt.
    let id = relish_batch(
        &harness.base_url,
        &format!("[job.hang]\n{hang}replay_unknown = true\n"),
    )
    .await;
    let summary = harness.wait_done(id, 30).await;
    assert_eq!(summary["failed"], 1, "{summary}");
    assert_eq!(summary["succeeded"], 0, "{summary}");

    // By default a timed-out attempt is an unknown outcome: the command is
    // stopped, and the run waits for `relish batch replay` instead of retrying.
    let id = relish_batch(&harness.base_url, &format!("[job.hang-once]\n{hang}")).await;
    let http = reqwest::Client::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let summary: serde_json::Value = http
            .get(format!("{}/v1/batch/{id}", harness.base_url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let cohort = &summary["cohorts"][0];
        if cohort["unknown_owners"]
            .as_array()
            .is_some_and(|owners| !owners.is_empty())
            && cohort["active_commands"] == 0
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the timeout never stopped the command: {summary}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(50));
}

/// Run `relish agent ...` the way an agent's tool runner does: no terminal,
/// nothing on stdin, no connection settings in the environment.
fn run_agent(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    relish_command(home.path())
        .args(args)
        .stdin(std::process::Stdio::null())
        .env_remove("TERM")
        .output()
        .unwrap()
}

/// stdout as the one JSON document an agent command prints.
fn agent_envelope(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.matches('\n').count(), 1, "one line: {stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is JSON");
    assert_eq!(value["schema"], "relish.agent/v2");
    value
}

#[test]
fn agent_version_answers_without_a_terminal_or_stdin() {
    let output = run_agent(&["agent", "version"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty(), "{output:?}");
    let value = agent_envelope(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "version");
    assert_eq!(value["data"]["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn agent_ignores_the_output_flag() {
    let output = run_agent(&["-o", "yaml", "agent", "version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(agent_envelope(&output)["ok"], true);
}

#[test]
fn agent_usage_errors_are_envelopes_on_stdout_with_exit_2() {
    for args in [
        &["agent", "version", "--bogus"][..],
        &["agent", "nonsense"],
        &["agent"],
        &["agent", "version", "--max-bytes", "10"],
        &["--endpoint", "http://192.0.2.10:9117", "agent", "version"],
    ] {
        let output = run_agent(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        let value = agent_envelope(&output);
        assert_eq!(value["ok"], false, "{args:?}");
        assert_eq!(value["error"]["code"], "usage", "{args:?}");
    }
}

#[test]
fn agent_refuses_a_plaintext_remote_endpoint_from_the_environment_with_an_envelope() {
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .args(["agent", "version"])
        .stdin(std::process::Stdio::null())
        .env("RELIABURGER_ENDPOINT", "http://192.0.2.10:9117")
        .env_remove("RELIABURGER_TOKEN")
        .env_remove("RELIABURGER_CA_CERT")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let value = agent_envelope(&output);
    assert_eq!(value["error"]["code"], "usage");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("must use HTTPS"),
        "{value}"
    );
}

#[test]
fn agent_help_is_ordinary_help() {
    let output = run_agent(&["agent", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("--max-bytes"));
}

/// #1574: the real binary makes a workspace from its own source, and `diff`
/// sees an edit to it. Building and testing are covered with fake cargos in
/// the unit tests; this proves the wiring and the real bundle.
#[test]
fn agent_patch_init_then_diff_shows_the_edit() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("fix");
    let dir_text = dir.to_str().unwrap();
    let output = run_agent(&["agent", "patch", "init", dir_text]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let init = agent_envelope(&output);
    assert_eq!(init["command"], "patch init");
    assert_eq!(init["data"]["branch"], "patch");
    assert!(dir.join("src/relish/agent/patch.rs").is_file());

    let path = dir.join("src/relish/agent/patch.rs");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("// a fix\n");
    std::fs::write(&path, text).unwrap();
    let output = run_agent(&["agent", "patch", "diff", dir_text]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let diff = agent_envelope(&output);
    assert_eq!(diff["command"], "patch diff");
    assert_eq!(
        diff["data"]["files"],
        serde_json::json!([{
            "path": "src/relish/agent/patch.rs",
            "status": "modified",
            "insertions": 1,
            "deletions": 0
        }])
    );
    assert!(diff["data"]["diff"].as_str().unwrap().contains("+// a fix"));
    assert_eq!(diff["data"]["build_changes"], serde_json::json!([]));
}

/// #1691: an agent with only `relish` hands `patch apply` a diff whose hunk
/// counts are wrong, inline as one argument starting `---`; it applies,
/// and `patch diff` prints it with headers git wrote. A hunk that doesn't
/// match is a usage error that names it.
#[test]
fn agent_patch_apply_takes_a_miscounted_diff_and_diff_prints_a_correct_one() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("fix");
    let dir_text = dir.to_str().unwrap();
    let output = run_agent(&["agent", "patch", "init", dir_text]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let source = std::fs::read_to_string(dir.join("src/relish/agent/patch.rs")).unwrap();
    let first = source.lines().next().unwrap();
    let miscounted = format!(
        "--- a/src/relish/agent/patch.rs\n+++ b/src/relish/agent/patch.rs\n@@ -1,5 +1,9 @@\n-{first}\n+//! Patched by an agent.\n"
    );
    let output = run_agent(&["agent", "patch", "apply", dir_text, &miscounted]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let applied = agent_envelope(&output);
    assert_eq!(applied["command"], "patch apply");
    assert_eq!(applied["data"]["files"][0]["hunks"][0]["recounted"], true);

    let output = run_agent(&["agent", "patch", "diff", dir_text]);
    let diff = agent_envelope(&output);
    let text = diff["data"]["diff"].as_str().unwrap();
    assert!(text.contains("@@ -1,4 +1,4 @@"), "{text}");
    assert!(text.contains("+//! Patched by an agent."), "{text}");

    let wrong = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-no such line\n+x\n";
    let output = run_agent(&["agent", "patch", "apply", dir_text, wrong]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let refused = agent_envelope(&output);
    assert_eq!(refused["error"]["code"], "usage");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("hunk 1 of src/lib.rs"),
        "{refused}"
    );
}

#[test]
fn agent_patch_on_a_directory_that_is_not_a_workspace_is_not_found() {
    let root = tempfile::tempdir().unwrap();
    let output = run_agent(&["agent", "patch", "diff", root.path().to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(5));
    let value = agent_envelope(&output);
    assert_eq!(value["error"]["code"], "not_found");
}

#[test]
fn agent_schema_stays_within_a_small_budget() {
    let output = run_agent(&["agent", "schema", "--max-bytes", "1024"]);
    assert!(output.stdout.len() <= 1024, "{} bytes", output.stdout.len());
    let value = agent_envelope(&output);
    // The whole schema is far over 1 KiB and mostly objects, which the
    // budget never trims, so this either trims the command list or says the
    // budget is too small. Both are answers inside the budget.
    if value["ok"] == true {
        assert_eq!(value["truncated"], true);
    } else {
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(value["error"]["code"], "usage");
    }
}

#[test]
fn agent_report_writes_a_redacted_draft_and_posts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let evidence = dir.path().join("diagnose.json");
    std::fs::write(
        &evidence,
        r#"{"node_id": "wolf4", "detail": "wolf4 at 192.0.2.17 sent rbrg_0123abcd"}"#,
    )
    .unwrap();
    let out = dir.path().join("report");
    let output = run_agent(&[
        "agent",
        "report",
        "--title",
        "wolf4 is reported dead",
        "--what-happened",
        "diagnose said wolf4 was dead",
        "--expected",
        "no finding",
        "--not-tested",
        "more than two nodes",
        "--caught-by",
        "smoker-fault",
        "--finding",
        "node-dead",
        "--evidence",
        evidence.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let value = agent_envelope(&output);
    assert_eq!(value["command"], "report");
    assert_eq!(
        value["data"]["title"],
        "agent: [unverified] node-1 is reported dead"
    );
    let post = value["next"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(post["read_only"], false);
    assert!(
        post["run"]
            .as_str()
            .unwrap()
            .starts_with("gh issue create ")
    );
    for name in ["issue.md", "bundle.json", "MANIFEST.json"] {
        let text = std::fs::read_to_string(out.join(name)).unwrap();
        for planted in ["wolf4", "192.0.2.17", "rbrg_0123abcd"] {
            assert!(!text.contains(planted), "{planted} in {name}");
        }
    }
}

/// The secrets and addresses [`stub_bun_with_leaky_logs`] plants.
const LEAKY_PLANTED: &[&str] = &["rbrg_0123abcd", "logpw-hunter2", "10.1.2.3", "wolf4"];

/// A stub Bun whose `payments` app logged a token, a password and an
/// address on node `wolf4`; everything else it's asked answers 404 (#2793).
async fn stub_bun_with_leaky_logs() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, routing::get};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let entries = serde_json::json!({
        "entries": [
            {"timestamp": now - 60, "sequence": 1, "instance": "payments-0", "node": "wolf4",
             "stream": "Stderr", "line": "checkout failed: token rbrg_0123abcd refused by 10.1.2.3"},
            {"timestamp": now - 59, "sequence": 2, "instance": "payments-0", "node": "wolf4",
             "stream": "Stderr", "line": "login failed user=bob password=logpw-hunter2"},
        ],
        "node_count": 1,
        "warnings": [],
    });
    let app = Router::new()
        .route(
            "/v1/health",
            get(|| async { Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/v1/logs/query/{app}/{namespace}",
            get(move || {
                let entries = entries.clone();
                async move { Json(entries) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), server)
}

/// The text flags every report needs.
const REPORT_FIELDS: &[&str] = &[
    "--title",
    "payments logs a token",
    "--what-happened",
    "the payments app wrote its token to stderr",
    "--expected",
    "no token in the logs",
    "--not-tested",
    "any other app",
    "--caught-by",
    "test",
    "--finding",
    "token-in-logs",
];

/// #2793: `--collect` reads the app's logs and a diagnosis from the
/// cluster, and the report redacts them: the bundle holds the log lines,
/// the manifest counts what was taken out, and no planted string is in any
/// file or the answer.
#[tokio::test]
async fn agent_report_collects_logs_and_a_diagnosis_and_redacts_them() {
    let (endpoint, server) = stub_bun_with_leaky_logs().await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("report");
    let mut args = vec!["agent", "report"];
    args.extend_from_slice(REPORT_FIELDS);
    args.extend([
        "--collect",
        "logs=payments",
        "--collect",
        "diagnose=payments",
        "--out",
        out.to_str().unwrap(),
    ]);
    let output = run_against(&endpoint, &args).await;
    server.abort();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let value = agent_envelope(&output);
    assert_eq!(value["ok"], true, "{value}");
    let mut texts = vec![("the answer".to_string(), stdout)];
    for name in ["issue.md", "bundle.json", "MANIFEST.json"] {
        texts.push((
            name.to_string(),
            std::fs::read_to_string(out.join(name)).unwrap(),
        ));
    }
    for (name, text) in &texts {
        for planted in LEAKY_PLANTED {
            assert!(!text.contains(planted), "{planted} in {name}:\n{text}");
        }
    }
    let bundle = &texts[2].1;
    assert!(bundle.contains("checkout failed: token rbrg_"), "{bundle}");
    assert!(
        bundle.contains("relish agent diagnose --app payments"),
        "{bundle}"
    );
    let manifest: serde_json::Value = serde_json::from_str(&texts[3].1).unwrap();
    assert_eq!(manifest["logs"], "collected_only");
    let logs = manifest["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "relish agent logs payments")
        .unwrap();
    assert_eq!(logs["kind"], "collected");
    assert!(
        !logs["redactions"].as_object().unwrap().is_empty(),
        "{logs}"
    );
}

/// #2793 and #2794: `--evidence -` reads standard input, and `--out -`
/// answers with the draft and writes nothing.
#[test]
fn agent_report_reads_stdin_and_prints_the_draft_without_writing() {
    use std::io::Write as _;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut args = vec!["agent", "report"];
    args.extend_from_slice(REPORT_FIELDS);
    args.extend(["--evidence", "-", "--out", "-"]);
    let mut child = relish_command(home.path())
        .args(&args)
        .current_dir(cwd.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env_remove("TERM")
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"payments-0 at 10.1.2.3 printed rbrg_0123abcd and password=logpw-hunter2\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    // A bare host name in prose isn't recognised (manual 16), so this
    // input carries only the shapes the rules know.
    for planted in ["rbrg_0123abcd", "logpw-hunter2", "10.1.2.3"] {
        assert!(!stdout.contains(planted), "{planted}: {stdout}");
    }
    let value = agent_envelope(&output);
    let draft = &value["data"]["draft"];
    assert!(
        draft["issue_md"]
            .as_str()
            .unwrap()
            .contains("### What happened"),
        "{draft}"
    );
    assert_eq!(draft["bundle"]["evidence"][0]["name"], "stdin");
    assert!(
        !draft["manifest"]["redactions"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert_eq!(value["data"]["dir"], serde_json::Value::Null);
    assert_eq!(
        std::fs::read_dir(cwd.path()).unwrap().count(),
        0,
        "--out - wrote something"
    );
    let post = value["next"].as_array().unwrap().last().unwrap();
    assert_eq!(post["read_only"], false);
    assert!(
        post["run"].as_str().unwrap().ends_with("--body-file -"),
        "{post}"
    );
}

/// A stub Bun that answers `/v1/events` with one health-check restart of
/// `web-0` and the event before it, and refuses `/v1/audit` the way a
/// token without audit access is refused (#1685).
async fn stub_bun_with_a_health_restart() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, routing::get};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let details = reliaburger::bun::restart::restart_decision(
        "restart.health_failed",
        "default__web-0",
        2,
        &reliaburger::bun::restart::RestartPolicy::default(),
    )
    .with("consecutive_failures", 2)
    .with("threshold", 2)
    .into_details();
    let events = serde_json::json!({
        "events": [
            {
                "sequence": 1, "timestamp": now - 40, "kind": "health",
                "severity": "warning", "app": "web", "namespace": "default",
                "node": "node-1", "message": "instance default__web-0 became unhealthy"
            },
            {
                "sequence": 2, "timestamp": now - 30, "kind": "restart",
                "severity": "warning", "app": "web", "namespace": "default",
                "node": "node-1", "details": details,
                "message": "instance default__web-0 restarted (attempt 2)"
            }
        ],
        "warnings": []
    });
    let app = Router::new()
        .route(
            "/v1/events",
            get(move || {
                let events = events.clone();
                async move { Json(events) }
            }),
        )
        .route(
            "/v1/audit",
            get(|| async {
                (
                    axum::http::StatusCode::FORBIDDEN,
                    "insufficient permissions",
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, server)
}

/// A single node on v0.2.7 whose binary isn't the one the release
/// publishes, for `relish verify` and `relish agent verify` (#1689).
async fn drifted_node() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, http::StatusCode, routing::get};
    let app = Router::new()
        .route(
            "/v1/upgrade/cluster",
            get(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": reliaburger::upgrade::NO_COUNCIL})),
                )
            }),
        )
        .route(
            "/v1/version",
            get(|| async {
                Json(serde_json::json!({
                    "version": "v0.2.7",
                    "binary_sha256": "9f3c".repeat(16),
                    "platform": "linux-x86_64",
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, server)
}

/// Release metadata for v0.2.7 naming other bytes than the node runs.
fn published_metadata(directory: &std::path::Path) -> std::path::PathBuf {
    let path = directory.join("metadata.json");
    let document = serde_json::json!({
        "schema": 1,
        "latest": "v0.2.7",
        "releases": [{"version": "v0.2.7", "platforms": {"linux-x86_64": {
            "url": "https://releases.invalid/bun-linux-x86_64",
            "sha256": "41aa".repeat(16),
            "embedded_signature": "c2ln",
        }}}],
    });
    std::fs::write(&path, document.to_string()).unwrap();
    path
}

async fn run_against(endpoint: &str, args: &[&str]) -> Output {
    // Pay `relish`'s first launch before the 60 s bound starts (#1149).
    crate::bun_process::first_launch_binaries();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_relish"))
            .args(args)
            .stdin(std::process::Stdio::null())
            .env("RELIABURGER_ENDPOINT", endpoint)
            .env_remove("RELIABURGER_TOKEN")
            .env_remove("RELIABURGER_CA_CERT")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

/// #1685: `relish agent explain --restart` answers with the rule, the
/// evidence and the event before it, and says the audit log was unreadable.
#[tokio::test]
async fn agent_explain_says_why_an_instance_restarted() {
    let (endpoint, server) = stub_bun_with_a_health_restart().await;
    let output = run_against(&endpoint, &["agent", "explain", "--restart", "web-0"]).await;
    server.abort();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value = agent_envelope(&output);
    assert_eq!(value["command"], "explain");
    let decision = &value["data"]["decisions"][0];
    assert_eq!(decision["rule"], "restart.health_failed");
    assert_eq!(decision["evidence"]["threshold"], "2");
    assert_eq!(decision["related"][0]["kind"], "health");
    assert_eq!(
        decision["decided_in"]["function"], "restart_published_unhealthy",
        "{decision}"
    );
    assert_eq!(value["data"]["sources"][1]["state"], "unknown");
}

/// #1685: the timeline merges what the stub has, newest first, as an agent
/// envelope and as a table.
#[tokio::test]
async fn timeline_lists_what_changed_newest_first() {
    let (endpoint, server) = stub_bun_with_a_health_restart().await;
    let agent = run_against(&endpoint, &["agent", "timeline", "--since", "10m"]).await;
    let human = run_against(&endpoint, &["timeline", "--since", "10m"]).await;
    server.abort();
    assert_eq!(agent.status.code(), Some(0), "{agent:?}");
    let value = agent_envelope(&agent);
    let kinds: Vec<&str> = value["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["restart", "health"]);
    assert_eq!(
        value["next"][0]["run"],
        "relish agent explain --restart default__web-0"
    );
    assert!(human.status.success(), "{human:?}");
    let table = String::from_utf8_lossy(&human.stdout);
    assert!(table.contains("restart.health_failed"), "{table}");
    assert!(table.contains("audit: unknown"), "{table}");
}

/// #1689: offline, against a node whose binary drifted, both commands say
/// `mismatch` and name the node; the human one exits 1, the agent one 0.
/// Nothing touches the network: `--metadata` turns it off.
#[tokio::test]
async fn verify_finds_a_drifted_node_offline() {
    let directory = tempfile::tempdir().unwrap();
    let metadata = published_metadata(directory.path());
    let metadata = metadata.to_str().unwrap();
    let (endpoint, server) = drifted_node().await;

    let agent = run_against(&endpoint, &["agent", "verify", "--metadata", metadata]).await;
    assert_eq!(agent.status.code(), Some(0), "an answer exits 0");
    let envelope: serde_json::Value = serde_json::from_slice(&agent.stdout).unwrap();
    assert_eq!(envelope["command"], "verify");
    let data = &envelope["data"];
    assert_eq!(data["verdict"], "mismatch", "{data}");
    assert_eq!(data["reasons"][0]["code"], "hash_mismatch");
    assert_eq!(data["reasons"][0]["node"], "this node");
    assert_eq!(data["nodes"][0]["hash"], "fail");
    assert_eq!(data["metadata"][0], metadata);

    let human = run_against(&endpoint, &["verify", "--metadata", metadata]).await;
    assert_eq!(human.status.code(), Some(1), "a mismatch exits 1");
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.starts_with("mismatch: "), "{text}");
    assert!(text.contains("this node"), "{text}");

    let json = run_against(&endpoint, &["-o", "json", "verify", "--metadata", metadata]).await;
    assert_eq!(json.status.code(), Some(1));
    let data: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(data["verdict"], "mismatch");

    server.abort();
    let _ = server.await;
}

/// A Bun that answers the commands #2012 found printing prose under
/// `-o json`: `apply`, `join-token list`, `join-token revoke`,
/// `identity rotate-signing-key`, and `nodes` on a standalone node.
async fn stub_bun_for_change_commands() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{
        Router,
        routing::{get, post},
    };
    let app = Router::new()
        .route(
            "/v1/health",
            get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/v1/apply",
            post(|| async {
                let complete = serde_json::json!({
                    "type": "Complete", "created": 1, "instances": ["default__web-0"],
                });
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {complete}\n\n"),
                )
            }),
        )
        .route(
            "/v1/cluster/nodes",
            get(|| async { axum::Json(serde_json::json!([])) }),
        )
        .route(
            "/v1/join-token/list",
            get(|| async {
                axum::Json(serde_json::json!({"join_tokens": [{
                    "id": "a1b2c3d4", "node_id": "node-02",
                    "expires_at": 4_102_444_800u64, "consumed": false,
                }]}))
            }),
        )
        .route(
            "/v1/join-token/revoke",
            post(|| async { axum::Json(serde_json::json!({"revoked": 2})) }),
        )
        .route(
            "/v1/identity/signing-key/rotate",
            post(|| async {
                axum::Json(serde_json::json!({
                    "key_id": "k2", "retiring_key_id": "k1", "retire_after": 4_102_444_800u64,
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, server)
}

/// #2012: every command that accepts `-o json` prints data, not prose. These
/// four used to print their human line whatever `-o` said, and `nodes` on a
/// standalone node said "no cluster nodes" instead of an empty list.
#[tokio::test]
async fn change_commands_print_data_under_output_json_and_yaml() {
    let (endpoint, server) = stub_bun_for_change_commands().await;
    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("app.toml");
    std::fs::write(&manifest, "[app.web]\nscript = \"exec true\"\n").unwrap();
    let manifest = manifest.to_str().unwrap();

    let commands: [(&[&str], &str, serde_json::Value); 4] = [
        (&["apply", manifest], "created", serde_json::json!(1)),
        (
            &["join-token", "list"],
            "join_tokens",
            serde_json::json!([{
                "id": "a1b2c3d4", "node_id": "node-02",
                "expires_at": 4_102_444_800u64, "consumed": false,
            }]),
        ),
        (
            &["join-token", "revoke", "node-02"],
            "revoked",
            serde_json::json!(2),
        ),
        (
            &["identity", "rotate-signing-key"],
            "key_id",
            serde_json::json!("k2"),
        ),
    ];
    for (command, field, expected) in commands {
        for format in ["json", "yaml"] {
            let mut args = vec!["-o", format];
            args.extend_from_slice(command);
            let output = run_against(&endpoint, &args).await;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "relish {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let data: serde_json::Value = match format {
                "json" => serde_json::from_str(&stdout)
                    .unwrap_or_else(|e| panic!("relish {args:?} printed {stdout:?}: {e}")),
                _ => yaml_serde::from_str(&stdout)
                    .unwrap_or_else(|e| panic!("relish {args:?} printed {stdout:?}: {e}")),
            };
            assert_eq!(data[field], expected, "relish {args:?}: {data}");
        }
    }
    for format in ["json", "yaml"] {
        let output = run_against(&endpoint, &["-o", format, "nodes"]).await;
        assert!(output.status.success(), "relish -o {format} nodes");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let rows: Vec<serde_json::Value> = match format {
            "json" => serde_json::from_str(&stdout),
            _ => yaml_serde::from_str(&stdout).map_err(serde::de::Error::custom),
        }
        .unwrap_or_else(|e| panic!("relish -o {format} nodes printed {stdout:?}: {e}"));
        assert!(rows.is_empty(), "{rows:?}");
    }
    server.abort();
    let _ = server.await;
}

/// #2013: a cluster that doesn't answer is neither `DEGRADED` (1) nor
/// `DOWN` (2). `relish status` exits 3, "couldn't reach the cluster", in
/// every output format, with `--check` or without it.
#[tokio::test]
async fn status_exits_three_in_every_format_when_the_cluster_does_not_answer() {
    // Nothing listens on port 1.
    let endpoint = "http://127.0.0.1:1";
    for check in [false, true] {
        for format in ["human", "json", "yaml"] {
            let mut args = vec!["-o", format, "status", "--quick"];
            if check {
                args.push("--check");
            }
            let output = run_against(endpoint, &args).await;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(3),
                "relish {args:?}: stdout {stdout:?} stderr {stderr:?}"
            );
            match format {
                "human" => assert!(stderr.contains("error:"), "{stderr}"),
                "json" => {
                    let envelope: serde_json::Value = serde_json::from_str(&stdout).unwrap();
                    assert_eq!(envelope["ok"], false);
                    assert_eq!(envelope["error"]["code"], "unreachable");
                }
                _ => {
                    let envelope: serde_json::Value = yaml_serde::from_str(&stdout)
                        .unwrap_or_else(|e| panic!("relish {args:?} printed {stdout:?}: {e}"));
                    assert_eq!(envelope["ok"], false);
                    assert_eq!(envelope["error"]["code"], "unreachable");
                }
            }
        }
    }
}

/// A Bun whose summary endpoint and apply both answer `status`.
async fn stub_bun_answering(status: u16) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{
        Router,
        http::StatusCode,
        routing::{get, post},
    };
    let code = StatusCode::from_u16(status).unwrap();
    let app = Router::new()
        .route(
            "/v1/health",
            get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/v1/cluster/summary",
            get(move || async move { (code, "no") }),
        )
        .route("/v1/apply", post(move || async move { (code, "no") }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, server)
}

/// #2013: a summary the cluster refuses to give exits with the agent
/// envelope's code in every format: 3 for 401 (couldn't authenticate), 4
/// for 403 (refused), 5 for a 500 (anything else). Never 1 or 2, which
/// `--check` keeps for DEGRADED and DOWN.
#[tokio::test]
async fn status_without_a_summary_exits_with_the_envelope_code() {
    for (status, exit) in [(401, 3), (403, 4), (500, 5)] {
        let (endpoint, server) = stub_bun_answering(status).await;
        for format in ["human", "json", "yaml"] {
            let args = ["-o", format, "status", "--quick", "--check"];
            let output = run_against(&endpoint, &args).await;
            assert_eq!(
                output.status.code(),
                Some(exit),
                "HTTP {status}, relish {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        server.abort();
        let _ = server.await;
    }
}

/// #2012: an apply the node fails prints nothing on stdout under `-o json`
/// (the error goes to stderr) and exits non-zero, so a script never mistakes
/// it for an answer.
#[tokio::test]
async fn a_failed_apply_under_output_json_exits_non_zero_with_empty_stdout() {
    let (endpoint, server) = stub_bun_answering(500).await;
    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("app.toml");
    std::fs::write(&manifest, "[app.web]\nscript = \"exec true\"\n").unwrap();
    let output = run_against(
        &endpoint,
        &["-o", "json", "apply", manifest.to_str().unwrap()],
    )
    .await;
    server.abort();
    let _ = server.await;
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));
}

/// A Bun for `relish exec -o json` (#2815). Its `/v1/status` lists a
/// running `default/web` when `running` is set, and nothing otherwise; every
/// one-shot exec is answered with `status` and `body`.
async fn stub_bun_for_exec(
    running: bool,
    status: u16,
    body: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{
        Router,
        http::StatusCode,
        routing::{get, post},
    };
    let code = StatusCode::from_u16(status).unwrap();
    let instances = if running {
        serde_json::json!([{
            "id": "default__web-0",
            "app_name": "web",
            "namespace": "default",
            "state": "ready",
            "restart_count": 0,
            "host_port": null,
            "pid": null
        }])
    } else {
        serde_json::json!([])
    };
    let app = Router::new()
        .route(
            "/v1/status",
            get(move || {
                let instances = instances.clone();
                async move { axum::Json(instances) }
            }),
        )
        .route(
            "/v1/cluster/nodes",
            get(|| async { axum::Json(serde_json::json!([])) }),
        )
        .route(
            "/v1/exec/web/default",
            post(move || async move { (code, body) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, server)
}

/// What `relish exec -o json` printed on stdout, as JSON in the agent
/// envelope.
fn exec_envelope(output: &Output) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout isn't JSON ({error}): {output:?}"));
    assert_eq!(value["schema"], "relish.agent/v2", "{value}");
    assert_eq!(value["command"], "exec", "{value}");
    value
}

/// #2815: a command that ran is an answer, whatever its exit code. The code
/// is in `data.exit_code`, and relish exits with it.
#[tokio::test]
async fn exec_under_output_json_answers_with_the_command_exit_code() {
    let (endpoint, server) =
        stub_bun_for_exec(true, 200, r#"{"output":"hi\n","exit_code":3}"#).await;
    let output = run_against(&endpoint, &["-o", "json", "exec", "web", "--", "false"]).await;
    server.abort();
    let value = exec_envelope(&output);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["data"]["exit_code"], 3, "{value}");
    assert_eq!(value["data"]["command"][0], "false", "{value}");
    assert_eq!(
        value["data"]["output"]["untrusted"]["lines"][0], "hi",
        "{value}"
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
}

/// #2815: every way `relish exec -o json` can fail to run the command is an
/// agent envelope on stdout, with the envelope's code and exit status, never
/// an `error:` line on stderr.
#[tokio::test]
async fn exec_failures_under_output_json_are_agent_envelopes() {
    let not_running_here = r#"{"error":"no running instance of app \"web\" in namespace \"default\" on node \"node-1\"; it's placed on node-2 (relish exec finds the node for you)"}"#;
    let start_failed = r#"{"error":"container default__web-0 failed to start: exec failed: No such file or directory (os error 2)"}"#;
    for (running, status, body, code, exit, wording) in [
        (
            false,
            200,
            "{}",
            "not_found",
            5,
            "no running instance of default/web on any reachable node",
        ),
        (
            true,
            404,
            not_running_here,
            "not_found",
            5,
            "it's placed on node-2",
        ),
        (
            true,
            403,
            "insufficient permissions: requires deployer role",
            "forbidden",
            4,
            "requires deployer role",
        ),
        (
            true,
            500,
            start_failed,
            "api",
            5,
            "exec failed: No such file or directory",
        ),
    ] {
        let (endpoint, server) = stub_bun_for_exec(running, status, body).await;
        let output = run_against(&endpoint, &["-o", "json", "exec", "web", "--", "nosuch"]).await;
        server.abort();
        let value = exec_envelope(&output);
        assert_eq!(value["ok"], false, "HTTP {status}: {value}");
        assert_eq!(value["error"]["code"], code, "HTTP {status}: {value}");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains(wording), "HTTP {status}: {message}");
        // The node's JSON is unwrapped to its sentence.
        assert!(!message.contains(r#"{"error""#), "HTTP {status}: {message}");
        assert_eq!(
            output.status.code(),
            Some(exit),
            "HTTP {status}: {output:?}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("error:"),
            "HTTP {status}: {output:?}"
        );
    }

    // Nothing listens on port 1: the connection is refused.
    let output = run(&[
        "--endpoint",
        "http://127.0.0.1:1",
        "-o",
        "json",
        "exec",
        "web",
        "--",
        "true",
    ]);
    let value = exec_envelope(&output);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "unreachable", "{value}");
    assert_eq!(value["error"]["endpoint"], "http://127.0.0.1:1", "{value}");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
}

/// #2815: `-o json` is the one-shot form, so `-i` and `-t` are usage
/// errors, said plainly in the envelope with the command to run instead,
/// and refused before anything is sent.
#[test]
fn exec_under_output_json_refuses_a_session_as_a_usage_error() {
    for (flags, wording, instead) in [
        (&["-i"][..], "no stdin", "relish exec -i web"),
        (&["-t"][..], "terminal", "relish exec -it web"),
        (&["-it"][..], "terminal", "relish exec -it web"),
    ] {
        let mut args = vec!["--endpoint", "http://127.0.0.1:1", "-o", "json", "exec"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["web", "--", "cat"]);
        let output = run(&args);
        let value = exec_envelope(&output);
        assert_eq!(value["ok"], false, "{flags:?}: {value}");
        assert_eq!(value["error"]["code"], "usage", "{flags:?}: {value}");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(!message.contains("invalid --"), "{flags:?}: {message}");
        assert!(message.contains(wording), "{flags:?}: {message}");
        let hint = value["error"]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains(instead), "{flags:?}: {hint}");
        assert_eq!(output.status.code(), Some(2), "{flags:?}: {output:?}");
    }
}

/// #2115: `relish snapshot list --from` reads an object store directly,
/// with no master key and no running cluster, and lists what every node
/// uploaded for the app, newest first, in JSON.
#[tokio::test]
async fn snapshot_list_from_reads_archives_without_a_cluster_or_key() {
    use reliaburger::grill::snapshot::{SNAPSHOT_META_SCHEMA, SnapshotManager, SnapshotMeta};
    use std::time::{Duration, SystemTime};

    let destination = tempfile::tempdir().unwrap();
    let url = format!("file://{}", destination.path().display());
    for (node, secs) in [("node-a", 1_000), ("node-b", 2_000)] {
        let volumes = tempfile::tempdir().unwrap();
        let meta = SnapshotMeta {
            schema: SNAPSHOT_META_SCHEMA,
            namespace: "default".to_string(),
            app: "db".to_string(),
            volume_path: "/data".to_string(),
            name: secs.to_string(),
            created_at: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            size_bytes: 0,
            exports: Vec::new(),
        };
        let snapshots = SnapshotManager::new(volumes.path());
        let dir = snapshots.snapshot_path(&meta);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state"), node).unwrap();
        snapshots.write_meta(&dir, &meta).unwrap();
        let uploader = reliaburger::bun::snapshot_worker::SnapshotUploader::from_url(
            &url,
            node,
            Duration::from_secs(60),
            std::sync::Arc::new(reliaburger::grill::archive::ArchiveSeal::new(
                [5; 32],
                "sha256:suite".to_string(),
            )),
        )
        .unwrap();
        let report = reliaburger::bun::snapshot_worker::snapshot_tick(
            volumes.path(),
            7,
            Some(&uploader),
            SystemTime::now(),
            &reliaburger::bun::snapshot_scope::SnapshotScope::Everything,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
    }

    let output = run(&["snapshot", "list", "db", "--from", &url, "-o", "json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    // Every string came from the bucket, unauthenticated: it's marked so.
    let text = |value: &serde_json::Value| {
        assert_eq!(value["untrusted"]["origin"], "archive_manifest", "{value}");
        value["untrusted"]["lines"][0].as_str().unwrap().to_string()
    };
    let nodes: Vec<String> = rows.iter().map(|row| text(&row["node"])).collect();
    assert_eq!(nodes, ["node-b", "node-a"]);
    assert_eq!(text(&rows[0]["cluster"]), "sha256:suite");
    assert_eq!(rows[0]["created_at"], "1970-01-01T00:33:20Z");
    assert!(text(&rows[0]["manifest"]).contains("/manifests/"));
    assert!(rows[0].get("error").is_none());

    let human = run(&["snapshot", "list", "db", "--from", &url]);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("node-b") && text.contains("node-a"), "{text}");

    // A snapshot name planted with a terminal escape prints without it.
    let manifests: Vec<_> = walk(destination.path())
        .into_iter()
        .filter(|path| path.to_string_lossy().contains("/manifests/"))
        .collect();
    let mut planted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifests[0]).unwrap()).unwrap();
    planted["snapshot"] = "\u{1b}]0;owned\u{7}evil\u{202e}".into();
    std::fs::write(&manifests[0], serde_json::to_vec(&planted).unwrap()).unwrap();
    let planted = run(&["snapshot", "list", "db", "--from", &url]);
    let printed = String::from_utf8_lossy(&planted.stdout);
    assert!(printed.contains("evil"), "{printed}");
    assert!(
        !printed.contains('\u{1b}') && !printed.contains('\u{202e}'),
        "{printed:?}"
    );

    let empty = run(&["snapshot", "list", "web", "--from", &url]);
    assert!(empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stdout).contains("no archives for default/web"));
}

/// Every file under `root`.
fn walk(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// #632: `relish snapshot rehearse` picks its archives from the store
/// before it asks the cluster for anything, so an empty store is refused by
/// name, with a non-zero exit, and nothing is started.
#[test]
fn snapshot_rehearse_refuses_a_store_with_no_archive_for_the_app() {
    let destination = tempfile::tempdir().unwrap();
    let url = format!("file://{}", destination.path().display());
    let output = run(&[
        "snapshot",
        "rehearse",
        "db",
        "--from",
        &url,
        "--validate",
        "pg_isready",
        "-U",
        "postgres",
    ]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no readable archive"), "{stderr}");
}
