//! What `relish apply` reads: a Reliaburger TOML file, or Kubernetes YAML,
//! from a local path, an `https://` URL or standard input (`-f -`).
//!
//! Kubernetes YAML goes through the importer in memory, so "run your
//! Kubernetes app" is one command. The migration report still goes to
//! stderr: applying a manifest mustn't hide what the import approximated or
//! dropped. `relish import` stays for people who want the TOML.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Config;

use super::RelishError;

/// Largest manifest we'll download. Real manifests are kilobytes.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// How long a manifest download may take, connection included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Where a manifest comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestSource {
    /// A local file.
    File(PathBuf),
    /// An `https://` URL.
    Url(String),
    /// Standard input, spelt `-` (#2858): `relish apply -f -` reads what
    /// another command printed, without a file in between.
    Stdin,
}

impl ManifestSource {
    /// Read a command-line argument: `-` is standard input, `https://…` a
    /// URL, anything else a path. Plain `http://` is refused: a manifest
    /// decides what runs.
    pub fn parse(argument: &str) -> Result<Self, RelishError> {
        if argument == "-" {
            return Ok(Self::Stdin);
        }
        if argument.starts_with("https://") {
            return Ok(Self::Url(argument.to_string()));
        }
        if argument.starts_with("http://") {
            return Err(RelishError::ManifestFetch {
                url: argument.to_string(),
                reason: "only https:// URLs are accepted".to_string(),
            });
        }
        Ok(Self::File(PathBuf::from(argument)))
    }
}

/// The manifest languages `relish apply` understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestFormat {
    /// Reliaburger's own TOML.
    Reliaburger,
    /// Kubernetes YAML or JSON (a document with top-level `apiVersion` and `kind`).
    Kubernetes,
}

/// Tell Kubernetes YAML or JSON from Reliaburger TOML by its shape.
///
/// A top-level `apiVersion:` line is invalid TOML, so a document with one
/// (and a `kind:`) can only be Kubernetes.
pub fn detect_format(content: &str) -> ManifestFormat {
    let top_level = |key: &str| content.lines().any(|line| line.starts_with(key));
    // TOML can't open with `{`, so a JSON object naming its apiVersion and
    // kind is Kubernetes JSON, which the YAML importer reads as it is.
    let json = content.trim_start().starts_with('{')
        && content.contains("\"apiVersion\"")
        && content.contains("\"kind\"");
    if json || (top_level("apiVersion:") && top_level("kind:")) {
        ManifestFormat::Kubernetes
    } else {
        ManifestFormat::Reliaburger
    }
}

/// A manifest, parsed into Reliaburger config.
#[derive(Debug)]
pub struct LoadedManifest {
    /// The config to apply.
    pub config: Config,
    /// The import's migration report, when the manifest was Kubernetes YAML.
    pub migration_report: Option<String>,
}

/// Read and parse a manifest from `source`.
pub async fn load(source: &ManifestSource) -> Result<LoadedManifest, RelishError> {
    let content = match source {
        ManifestSource::File(path) => read_file(path)?,
        ManifestSource::Url(url) => fetch(url).await?,
        ManifestSource::Stdin => read_stdin(tokio::io::stdin(), MAX_MANIFEST_BYTES).await?,
    };
    parse(&content)
}

/// Read a manifest from `input`, standard input in `relish apply -f -`, as
/// bounded as a download: at most `limit` bytes of UTF-8. Nothing at all is
/// refused, so an empty pipe doesn't look like an apply of no apps.
async fn read_stdin<R>(input: R, limit: usize) -> Result<String, RelishError>
where
    // `AsyncRead + Unpin`: anything tokio can read from without pinning it
    // first, so a test can hand in a byte slice instead of the real stdin.
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;
    let refused = |reason: String| RelishError::InvalidArgument {
        argument: "manifest on standard input".to_string(),
        reason,
    };
    let mut body = Vec::new();
    // One byte over the limit tells "exactly the limit" from "more".
    input.take(limit as u64 + 1).read_to_end(&mut body).await?;
    if body.len() > limit {
        return Err(refused(format!("it is larger than {limit} bytes")));
    }
    let text = String::from_utf8(body).map_err(|_| refused("it is not UTF-8 text".to_string()))?;
    if text.trim().is_empty() {
        return Err(refused(
            "nothing arrived; pipe a manifest in, as in `cat app.toml | relish apply -f -`"
                .to_string(),
        ));
    }
    Ok(text)
}

/// Read and parse a local manifest file. `lint`, `deploy`, `diff` and
/// `compile` use this, so they read what `apply` reads.
pub fn load_file(path: &Path) -> Result<LoadedManifest, RelishError> {
    parse(&read_file(path)?)
}

/// Parse manifest text, importing it first when it's Kubernetes YAML.
pub fn parse(content: &str) -> Result<LoadedManifest, RelishError> {
    match detect_format(content) {
        ManifestFormat::Reliaburger => {
            // Templates expand here, so everything that reads a manifest
            // (apply, lint, diff, compile, plan) sees only ordinary apps.
            let mut config = Config::parse(content).map_err(|error| {
                if is_compose(content) {
                    RelishError::ComposeFile
                } else {
                    error.into()
                }
            })?;
            config
                .expand_templates()
                .map_err(crate::config::ConfigError::from)?;
            Ok(LoadedManifest {
                config,
                migration_report: None,
            })
        }
        ManifestFormat::Kubernetes => import(content),
    }
}

/// Whether text that didn't parse as TOML is a Docker Compose file, which
/// only `relish import` reads.
#[cfg(feature = "kubernetes")]
fn is_compose(content: &str) -> bool {
    super::compose_import::looks_like_compose(content)
}

#[cfg(not(feature = "kubernetes"))]
fn is_compose(_content: &str) -> bool {
    false
}

#[cfg(feature = "kubernetes")]
fn import(content: &str) -> Result<LoadedManifest, RelishError> {
    let result = super::k8s_import::import_from_yaml(content)?;
    Ok(LoadedManifest {
        config: result.config,
        migration_report: Some(result.report.to_string()),
    })
}

#[cfg(not(feature = "kubernetes"))]
fn import(_content: &str) -> Result<LoadedManifest, RelishError> {
    Err(RelishError::FormatFailed(
        "this relish was built without Kubernetes support; convert the manifest to TOML"
            .to_string(),
    ))
}

/// Read a local file, naming it in the error when it can't be read.
pub fn read_file(path: &Path) -> Result<String, RelishError> {
    std::fs::read_to_string(path).map_err(|source| {
        crate::config::ConfigError::ReadFile {
            path: path.to_path_buf(),
            cause: source,
        }
        .into()
    })
}

/// Download a manifest over HTTPS, bounded in size and time. Redirects must
/// stay on HTTPS too.
async fn fetch(url: &str) -> Result<String, RelishError> {
    let failed = |reason: String| RelishError::ManifestFetch {
        url: url.to_string(),
        reason,
    };
    let client = crate::http_client::builder()
        .https_only(true)
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| failed(e.to_string()))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if !response.status().is_success() {
        return Err(failed(format!("server answered {}", response.status())));
    }
    read_bounded(response, MAX_MANIFEST_BYTES)
        .await
        .map_err(failed)
}

/// Read a response body as UTF-8, refusing more than `limit` bytes.
async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Result<String, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("manifest is larger than {limit} bytes"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > limit {
            return Err(format!("manifest is larger than {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| "manifest is not UTF-8 text".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEPLOYMENT: &str = r#"
apiVersion: apps/v1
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
        ports:
        - containerPort: 80
"#;

    #[test]
    fn https_urls_and_paths_parse_and_plain_http_is_refused() {
        assert_eq!(
            ManifestSource::parse("https://example.com/app.yaml").unwrap(),
            ManifestSource::Url("https://example.com/app.yaml".into())
        );
        assert_eq!(
            ManifestSource::parse("deploy/app.yaml").unwrap(),
            ManifestSource::File("deploy/app.yaml".into())
        );
        assert_eq!(ManifestSource::parse("-").unwrap(), ManifestSource::Stdin);
        // `./-` is still a file someone named `-`.
        assert_eq!(
            ManifestSource::parse("./-").unwrap(),
            ManifestSource::File("./-".into())
        );
        assert!(matches!(
            ManifestSource::parse("http://example.com/app.yaml"),
            Err(RelishError::ManifestFetch { .. })
        ));
    }

    #[test]
    fn kubernetes_yaml_is_told_apart_from_toml() {
        assert_eq!(detect_format(DEPLOYMENT), ManifestFormat::Kubernetes);
        assert_eq!(
            detect_format("[app.web]\nimage = \"nginx:1\"\n"),
            ManifestFormat::Reliaburger
        );
        // A TOML string that happens to mention apiVersion isn't YAML.
        assert_eq!(
            detect_format("[app.web]\nimage = \"x\"\n# apiVersion: v1\n"),
            ManifestFormat::Reliaburger
        );
    }

    /// #2110: someone coming from Compose tries `relish apply compose.yaml`
    /// first, and should hear about `relish import`, not a TOML parse error.
    #[cfg(feature = "kubernetes")]
    #[test]
    fn a_compose_file_is_refused_with_the_import_command() {
        let compose = "name: shop\nservices:\n  web:\n    image: nginx:1.27\n";
        let error = parse(compose).unwrap_err();
        assert!(matches!(error, RelishError::ComposeFile), "{error}");
        assert!(
            error.to_string().contains("relish import -f FILE"),
            "{error}"
        );
    }

    #[test]
    fn broken_toml_still_reports_the_parse_error() {
        let error = parse("[app.web\nimage = 1\n").unwrap_err();
        assert!(matches!(error, RelishError::Config(_)), "{error}");
    }

    #[test]
    fn an_unreadable_file_is_named_in_the_error() {
        let error = read_file(Path::new("/nonexistent/compose.yaml")).unwrap_err();
        assert!(
            error.to_string().contains("/nonexistent/compose.yaml"),
            "{error}"
        );
    }

    #[cfg(feature = "kubernetes")]
    #[test]
    fn kubernetes_yaml_imports_in_memory_with_its_report() {
        let loaded = parse(DEPLOYMENT).unwrap();
        let app = &loaded.config.app["web"];
        assert_eq!(app.image.as_deref(), Some("nginx:1"));
        assert_eq!(app.port, Some(80));
        let report = loaded.migration_report.unwrap();
        assert!(report.contains("Deployment/web"), "{report}");
    }

    const DEPLOYMENT_JSON: &str = r#"{
  "apiVersion": "apps/v1",
  "kind": "Deployment",
  "metadata": {"name": "web"},
  "spec": {"template": {"spec": {"containers": [{"name": "web", "image": "nginx:1"}]}}}
}"#;

    #[test]
    fn kubernetes_json_is_told_apart_from_toml() {
        assert_eq!(detect_format(DEPLOYMENT_JSON), ManifestFormat::Kubernetes);
    }

    #[cfg(feature = "kubernetes")]
    #[test]
    fn kubernetes_json_imports_like_yaml() {
        let loaded = parse(DEPLOYMENT_JSON).unwrap();
        assert_eq!(loaded.config.app["web"].image.as_deref(), Some("nginx:1"));
    }

    #[cfg(feature = "kubernetes")]
    #[test]
    fn local_files_load_through_the_same_parser() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web.yaml");
        std::fs::write(&path, DEPLOYMENT).unwrap();
        let loaded = load_file(&path).unwrap();
        assert!(loaded.config.app.contains_key("web"));
        assert!(loaded.migration_report.is_some());
    }

    #[test]
    fn toml_parses_without_a_report() {
        let loaded = parse("[app.web]\nimage = \"nginx:1\"\n").unwrap();
        assert!(loaded.config.app.contains_key("web"));
        assert!(loaded.migration_report.is_none());
    }

    fn response(body: &'static str) -> reqwest::Response {
        reqwest::Response::from(axum::http::Response::new(body))
    }

    #[tokio::test]
    async fn downloads_are_bounded_in_size() {
        assert_eq!(
            read_bounded(response("apiVersion: v1"), 64).await.unwrap(),
            "apiVersion: v1"
        );
        let refused = read_bounded(response("0123456789"), 4).await;
        assert!(refused.unwrap_err().contains("larger than 4 bytes"));
    }

    /// `apply -f -` reads what a file would hold (#2858), bounded like a
    /// download, and refuses an empty pipe rather than applying nothing.
    #[tokio::test]
    async fn standard_input_reads_like_a_file_and_is_bounded() {
        let manifest = "[app.web]\nimage = \"nginx:1\"\n";
        let from_stdin = read_stdin(manifest.as_bytes(), 1024).await.unwrap();
        assert_eq!(from_stdin, manifest);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.toml");
        std::fs::write(&path, manifest).unwrap();
        assert_eq!(
            format!("{:?}", parse(&from_stdin).unwrap().config),
            format!("{:?}", load_file(&path).unwrap().config)
        );

        let exact = read_stdin("0123".as_bytes(), 4).await.unwrap();
        assert_eq!(exact, "0123");
        let error = read_stdin("01234".as_bytes(), 4).await.unwrap_err();
        assert!(error.to_string().contains("larger than 4 bytes"), "{error}");
        let error = read_stdin(&[0xff_u8, 0xfe][..], 64).await.unwrap_err();
        assert!(error.to_string().contains("not UTF-8"), "{error}");
        let error = read_stdin(" \n".as_bytes(), 64).await.unwrap_err();
        assert!(error.to_string().contains("nothing arrived"), "{error}");
    }

    #[tokio::test]
    async fn a_missing_file_is_a_read_error() {
        let result = load(&ManifestSource::File("/definitely/missing.yaml".into())).await;
        assert!(matches!(result, Err(RelishError::Config(_))), "{result:?}");
    }
}
