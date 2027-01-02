use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::routing::{get, post};

use super::*;
use crate::bun::agent::ApplyEvent;
use crate::bun::capabilities::ServiceEndpoints;

const REFUSAL: &str = "an agent token can't change the cluster directly (this route requires the \
                       deployer role); propose the change with `relish agent propose`";

/// What the stub cluster answers.
#[derive(Clone)]
struct Answers {
    /// To every `/v1/apply`, when the caller isn't a deployer.
    refuse_caller: bool,
    /// `GET /v1/build/{id}`.
    build: serde_json::Value,
    /// To an apply that got past the caller's check.
    apply_status: StatusCode,
    /// The image the app `web` has before the apply, and after it.
    images: [Option<String>; 2],
}

impl Default for Answers {
    fn default() -> Self {
        Answers {
            refuse_caller: false,
            build: serde_json::json!({"status": "completed", "image": "web:v1"}),
            apply_status: StatusCode::OK,
            images: [None, Some(bound('a'))],
        }
    }
}

/// The digest of 64 `digit`s.
fn digest(digit: char) -> String {
    format!("sha256:{}", String::from(digit).repeat(64))
}

/// `web:v1`, bound to that digest.
fn bound(digit: char) -> String {
    format!("web:v1@{}", digest(digit))
}

/// A stub node and registry, and what reached them, in order.
struct Stub {
    client: BunClient,
    seen: Arc<Mutex<Vec<&'static str>>>,
}

impl Stub {
    async fn start(answers: Answers) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let note = |what: &'static str| {
            let seen = Arc::clone(&seen);
            move || seen.lock().unwrap().push(what)
        };
        let (uploaded, submitted) = (note("upload"), note("build"));
        let (checked, applied) = (note("check"), note("apply"));
        let status = answers.build.clone();
        let images = answers.images.clone();
        let asked = Arc::clone(&seen);
        // What the node runs: it hears of the new spec seconds after the
        // apply, so it still says the old image.
        let runs: Vec<_> = images[0]
            .iter()
            .map(|image| serde_json::json!({"resource": "app.web", "image": image}))
            .collect();
        // What the cluster holds.
        let spec = move || async move {
            let applied = asked.lock().unwrap().contains(&"apply");
            match &images[usize::from(applied)] {
                Some(image) => Ok(axum::Json(serde_json::json!({
                    "app": "web", "namespace": "default", "spec": {"image": image},
                }))),
                None => Err(StatusCode::NOT_FOUND),
            }
        };
        let empty = || async { axum::Json(serde_json::json!([])) };
        let app = axum::Router::new()
            .route("/v1/health", get(|| async { r#"{"status":"ok"}"# }))
            .route(
                "/v2/_buildcontext/blobs/uploads/",
                post(move || async move {
                    uploaded();
                    StatusCode::CREATED
                }),
            )
            .route(
                "/v1/build",
                post(move || async move {
                    submitted();
                    let accepted = serde_json::json!({
                        "build_id": 7,
                        "status": "running",
                        "platforms": ["linux/arm64"],
                        "platforms_from": "cluster",
                        "platforms_reason": "all 3 nodes",
                    });
                    (StatusCode::ACCEPTED, axum::Json(accepted))
                }),
            )
            .route(
                "/v1/build/{id}",
                get(move || async move { axum::Json(status) }),
            )
            .route(
                "/v1/apply",
                post(move |body: String| async move {
                    if answers.refuse_caller {
                        return (StatusCode::FORBIDDEN, REFUSAL.to_string());
                    }
                    if Config::parse(&body).is_err() {
                        checked();
                        return (StatusCode::BAD_REQUEST, "no such key".to_string());
                    }
                    applied();
                    let done = ApplyEvent::Complete {
                        created: 0,
                        instances: vec![],
                    };
                    let done = format!("data: {}", serde_json::to_string(&done).unwrap());
                    (answers.apply_status, format!("{done}\n\n"))
                }),
            )
            .route("/v1/cluster/nodes", get(empty))
            .route("/v1/apps", get(|| async { axum::Json(runs) }))
            .route("/v1/apps/web/default/spec", get(spec))
            .route("/v1/status", get(empty))
            .route("/v1/diagnostics/apps", get(empty))
            .route("/v1/diagnostics/rollouts", get(empty))
            .route("/v1/resolve", get(empty));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client =
            BunClient::new_with_token(&url, None).with_service_endpoints(ServiceEndpoints {
                registry: Some(url.clone()),
                ..Default::default()
            });
        Stub { client, seen }
    }

    fn seen(&self) -> Vec<&'static str> {
        self.seen.lock().unwrap().clone()
    }
}

const BUILD: &str = "[build.web]\ncontext = \"web\"\ndestination = \"pickle://web:v1\"\n";
const APP: &str = "[app.web]\nimage = \"web:v1\"\n";

/// `toml` in a directory that has the context `web/`.
fn manifest(toml: &str) -> (tempfile::TempDir, ManifestSource) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("web")).unwrap();
    std::fs::write(directory.path().join("web/Dockerfile"), "FROM scratch\n").unwrap();
    let path = directory.path().join("app.toml");
    std::fs::write(&path, toml).unwrap();
    (directory, ManifestSource::File(path))
}

async fn run_json(
    source: &ManifestSource,
    wait: bool,
    stub: &Stub,
) -> Result<serde_json::Value, (serde_json::Value, u8)> {
    let wait = wait.then_some(Wait {
        timeout: Some(Duration::from_millis(300)),
        poll: Duration::from_millis(50),
    });
    match build_and_apply(source, OutputFormat::Json, wait, &stub.client).await {
        Ok(data) => Ok(answer(data).unwrap()),
        Err(stopped) => Err(failure(stopped).unwrap()),
    }
}

fn stages_run(stages: &serde_json::Value) -> Vec<&str> {
    let took = stages["took"].as_array().unwrap();
    assert!(took.iter().all(|time| time["took_ms"].is_u64()), "{stages}");
    took.iter()
        .map(|time| time["stage"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_failed_build_stops_before_the_apply_and_names_the_build() {
    let stub = Stub::start(Answers {
        build: serde_json::json!({
            "status": "failed",
            "reason": "exit status 1\nRUN make: \u{1b}[31mno rule to make target",
        }),
        ..Default::default()
    })
    .await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    let (value, exit) = run_json(&source, true, &stub).await.unwrap_err();
    assert_eq!(stub.seen(), ["check", "upload", "build"]);
    assert_eq!(exit, 5);
    assert_eq!(value["ok"], false);
    assert_eq!(value["command"], "apply");
    let error = &value["error"];
    assert_eq!(error["code"], "build_failed");
    let stages = &error["stages"];
    assert_eq!(stages["reached"], "build");
    assert_eq!(stages_run(stages), ["build"]);
    assert_eq!(stages["image_count"], 0);
    let first = &stages["first_failure"];
    assert_eq!(first["stage"], "build");
    assert_eq!(first["what"], "[build.web] failed");
    // The build's own words are marked as such, cleaned, and nowhere else.
    let output = &first["output"]["untrusted"];
    assert_eq!(output["origin"], "build_output");
    assert_eq!(output["lines"][1], "RUN make: no rule to make target");
    assert!(value["untrusted_notice"].is_string(), "{value}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("[build.web] failed"), "{message}");
    assert!(!message.contains("no rule"), "{message}");
}

/// A build that prints a lot can't make the answer big.
#[tokio::test]
async fn a_long_build_output_is_cut() {
    let stub = Stub::start(Answers {
        build: serde_json::json!({
            "status": "failed",
            "reason": format!("{}\nthe end", vec!["x".repeat(5000); 200].join("\n")),
        }),
        ..Default::default()
    })
    .await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    let (value, _) = run_json(&source, false, &stub).await.unwrap_err();
    let output = &value["error"]["stages"]["first_failure"]["output"]["untrusted"];
    let lines = output["lines"].as_array().unwrap();
    assert!((2..=OUTPUT_LINES).contains(&lines.len()), "{}", lines.len());
    // The end is what says why it failed.
    assert_eq!(lines.last().unwrap(), "the end");
    assert_eq!(output["truncated"], true);
    let length = value.to_string().len();
    assert!(
        length <= crate::relish::agent::budget::DEFAULT_MAX_BYTES,
        "{length}"
    );
}

#[tokio::test]
async fn a_failed_apply_names_the_apply_and_the_images_already_built() {
    let stub = Stub::start(Answers {
        apply_status: StatusCode::INTERNAL_SERVER_ERROR,
        ..Default::default()
    })
    .await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    let (value, exit) = run_json(&source, true, &stub).await.unwrap_err();
    assert_eq!(stub.seen(), ["check", "upload", "build", "apply"]);
    assert_eq!(exit, 5);
    let stages = &value["error"]["stages"];
    assert_eq!(stages["reached"], "apply");
    assert_eq!(stages_run(stages), ["build", "apply"]);
    assert_eq!(stages["first_failure"]["stage"], "apply");
    assert_eq!(stages["images"][0]["image"], "web:v1");
    assert_eq!(stages["images"][0]["platforms_reason"], "all 3 nodes");
    assert!(value["untrusted_notice"].is_null());
}

#[tokio::test]
async fn an_app_that_never_gets_ready_names_the_wait_and_the_app() {
    let stub = Stub::start(Answers::default()).await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    let value = run_json(&source, true, &stub).await.unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["ready"], false);
    let stages = &value["data"]["stages"];
    assert_eq!(stages["reached"], "wait");
    assert_eq!(stages_run(stages), ["build", "apply", "wait"]);
    assert_eq!(stages["first_failure"]["stage"], "wait");
    let what = stages["first_failure"]["what"].as_str().unwrap();
    assert!(what.starts_with("web: "), "{what}");
    assert_eq!(value["next"][0]["run"], "relish apps web");
}

#[tokio::test]
async fn without_wait_the_answer_ends_at_the_apply() {
    let stub = Stub::start(Answers::default()).await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    let value = run_json(&source, false, &stub).await.unwrap();
    assert_eq!(stub.seen(), ["check", "upload", "build", "apply"]);
    let data = &value["data"];
    assert!(data["ready"].is_null(), "nothing waited: {data}");
    assert_eq!(data["applied"]["created"], 0);
    assert_eq!(data["stages"]["reached"], "apply");
    assert_eq!(data["stages"]["image_count"], 1);
    assert!(data["stages"]["first_failure"].is_null());
}

/// A rebuilt image with a new digest rolls its app out, and the answer says
/// so. It doesn't for an app that wasn't there, or whose digest stayed. The
/// digest is the cluster's: on three nodes, the one `relish` asked still ran
/// the old image right after the apply, so the answer never said it (#3377).
#[tokio::test]
async fn the_answer_says_an_app_rolls_out_only_when_its_digest_changed() {
    for (before, rolls_out) in [(Some('b'), 1), (Some('a'), 0), (None, 0)] {
        let stub = Stub::start(Answers {
            images: [before.map(bound), Some(bound('a'))],
            ..Default::default()
        })
        .await;
        let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
        for wait in [false, true] {
            stub.seen.lock().unwrap().clear();
            let value = run_json(&source, wait, &stub).await.unwrap();
            let stages = &value["data"]["stages"];
            assert_eq!(
                stages["rolling_out_count"], rolls_out,
                "{before:?}: {stages}"
            );
            let listed = stages["rolling_out"].as_array().unwrap();
            assert_eq!(listed.len(), rolls_out);
            if let Some(app) = listed.first() {
                assert_eq!(app["app"], "web");
                assert_eq!(app["image"], "web:v1");
                assert_eq!(app["was"], digest('b'));
                assert_eq!(app["now"], digest('a'));
            }
        }
    }
}

#[test]
fn people_read_that_a_new_digest_rolls_the_app_out() {
    let app = NewDigest {
        app: "web".to_string(),
        namespace: "shop".to_string(),
        image: "web:v1".to_string(),
        was: "sha256:b".to_string(),
        now: "sha256:a".to_string(),
    };
    assert_eq!(
        app.to_string(),
        "web (namespace shop): web:v1 has a new digest, so the app rolls out: sha256:a (was sha256:b)"
    );
}

/// A caller who may not apply gets apply's own refusal, and nothing of the
/// build has left their machine.
#[tokio::test]
async fn a_caller_who_may_not_apply_is_refused_before_anything_is_built() {
    let stub = Stub::start(Answers {
        refuse_caller: true,
        ..Default::default()
    })
    .await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    let (value, exit) = run_json(&source, true, &stub).await.unwrap_err();
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert_eq!(exit, 4);
    let error = apply_wait::apply_and_wait(
        &source,
        OutputFormat::Json,
        None,
        Duration::ZERO,
        &stub.client,
    )
    .await
    .unwrap_err();
    let plain: Envelope<()> = Envelope::failed(
        CommandName::Apply,
        BuildInfo::current(),
        lease_error(&error),
    );
    assert_eq!(value, serde_json::to_value(plain).unwrap());
    assert_eq!(value["error"]["code"], "forbidden");
}

/// The refusal for `source`, which must reach nothing.
async fn refusal(source: &ManifestSource) -> String {
    let stub = Stub::start(Answers::default()).await;
    let (value, exit) = run_json(source, false, &stub).await.unwrap_err();
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    assert_eq!(value["error"]["code"], "usage", "{value}");
    assert_eq!(exit, 2);
    let planned = plan(source, &stub.client).await.unwrap_err();
    let message = value["error"]["message"].as_str().unwrap().to_string();
    assert_eq!(message, planned.to_string(), "--dry-run refuses it too");
    message
}

#[tokio::test]
async fn a_manifest_that_isnt_a_local_file_is_refused() {
    let url = ManifestSource::Url("https://example.com/app.toml".to_string());
    for source in [url, ManifestSource::Stdin] {
        let message = refusal(&source).await;
        assert!(message.contains("must be a local file"), "{message}");
    }
}

#[tokio::test]
async fn a_manifest_with_nothing_to_build_is_refused() {
    let (_directory, source) = manifest(APP);
    let message = refusal(&source).await;
    assert!(message.contains("has no [build.NAME] section"), "{message}");
}

#[tokio::test]
async fn a_build_with_no_context_is_refused_before_any_other_is_built() {
    let (_directory, source) = manifest(&format!(
        "{BUILD}{APP}[build.worker]\ncontext = \"gone\"\ndestination = \"pickle://worker:v1\"\n"
    ));
    let message = refusal(&source).await;
    assert!(message.contains("[build.worker]"), "{message}");
}

/// `relish build` and `relish apply --build` hold the context, so they check
/// it, and nothing is uploaded when one section's isn't there (#3439).
#[tokio::test]
async fn a_missing_context_or_dockerfile_is_refused_before_anything_uploads() {
    let elsewhere = tempfile::tempdir().unwrap();
    let absolute = elsewhere.path().display();
    std::fs::write(elsewhere.path().join("file"), "").unwrap();
    std::fs::create_dir(elsewhere.path().join("empty")).unwrap();
    for (context, missing) in [
        ("gone".to_string(), "gone"),
        (format!("{absolute}/gone"), "gone"),
        (format!("{absolute}/file"), "file"),
        (format!("{absolute}/empty"), "Dockerfile"),
    ] {
        // `web` is fine and comes first: it mustn't be uploaded either.
        let (directory, source) = manifest(&format!(
            "{BUILD}{APP}[build.worker]\ncontext = \"{context}\"\n\
             destination = \"pickle://worker:v1\"\n"
        ));
        let message = refusal(&source).await;
        assert!(message.contains("[build.worker]"), "{message}");
        assert!(message.contains(missing), "{message}");

        let stub = Stub::start(Answers::default()).await;
        let ManifestSource::File(path) = &source else {
            unreachable!("manifest() writes a file");
        };
        let config = Config::from_file(path).unwrap();
        let error = BuildRun {
            client: &stub.client,
            builds: &config.build,
            directory: directory.path(),
            registry_port: None,
            timeout: BUILD_WAIT,
        }
        .build_all(&mut BuildReport { images: Vec::new() }, |_| {})
        .await
        .unwrap_err();
        assert!(stub.seen().is_empty(), "{context}: {:?}", stub.seen());
        let message = error.to_string();
        assert!(message.contains("[build.worker]"), "{message}");
        assert!(message.contains(missing), "{message}");
    }
}

/// A context named by its absolute path builds like any other.
#[tokio::test]
async fn an_absolute_context_is_uploaded_and_built() {
    let (directory, _) = manifest("");
    let path = directory.path().join("app.toml");
    let context = directory.path().join("web");
    let toml = BUILD.replace("\"web\"", &format!("\"{}\"", context.display()));
    std::fs::write(&path, format!("{toml}{APP}")).unwrap();
    let stub = Stub::start(Answers::default()).await;
    run_json(&ManifestSource::File(path), false, &stub)
        .await
        .unwrap();
    assert_eq!(stub.seen(), ["check", "upload", "build", "apply"]);
}

#[tokio::test]
async fn a_dry_run_says_what_it_would_build_and_builds_nothing() {
    let stub = Stub::start(Answers::default()).await;
    let (_directory, source) = manifest(&format!("{BUILD}{APP}"));
    // A token that may only read plans too, as `apply --dry-run` lets it.
    let plan = plan(&source, &stub.client).await.unwrap();
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    let text = plan.to_string();
    assert!(text.contains("would build [build.web] from "), "{text}");
    assert!(
        text.contains("for the architectures of the cluster's nodes, as pickle://web:v1"),
        "{text}"
    );
    assert!(text.contains("app.web"), "{text}");
    let value = serde_json::to_value(&plan).unwrap();
    assert_eq!(value["would_build"][0]["destination"], "pickle://web:v1");
    assert!(
        value["entries"].is_array(),
        "the plan is beside it: {value}"
    );
}

#[tokio::test]
async fn people_read_where_it_stopped_and_how_long_each_stage_took() {
    let mut stages = Stages::starting();
    stages.took = vec![
        StageTime {
            stage: Stage::Build,
            took_ms: 72_400,
        },
        StageTime {
            stage: Stage::Apply,
            took_ms: 900,
        },
    ];
    stages.failed("[build.web] failed".to_string(), None);
    assert_eq!(
        render_stopped(&stages),
        "stopped at [build.web] failed: nothing was applied\ntook build 1m12s, apply 0s\n"
    );
    stages.reached = Stage::Apply;
    stages.image_count = 1;
    assert!(render_stopped(&stages).starts_with("1 image(s) built and pushed, but the apply"));
}
