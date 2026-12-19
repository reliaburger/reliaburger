//! Lint findings about health checks (#2971, a #634 leftover).
//!
//! A check that fails restarts its instance unless it says
//! `restart = false`. That's right when the check asks about the instance
//! itself, and wrong when it asks about something the instance depends on:
//! when the database is down, every replica of every app that checks it is
//! restarted in turn, and restarting fixes nothing. So a check that looks
//! like a dependency probe, and still restarts, is a warning.
//!
//! "Looks like" is a heuristic. A config can't say what a check means, so
//! this looks for the shapes a dependency probe usually has and nothing
//! subtler: a path that names dependencies (`/health/deps`), or an exec
//! command that reaches another host (`pg_isready -h db.internal`,
//! `curl http://payments.internal/health`). A client that talks to its own
//! instance (`pg_isready -q`, `redis-cli ping`, `curl localhost:8080/`) is
//! fine, and so is any check with `restart = false`.

use super::app::{AppSpec, HealthProtocol, HealthSpec};

/// Words in a path that say a check is about the app's dependencies.
const DEPENDENCY_WORDS: &[&str] = &[
    "deps",
    "dependency",
    "dependencies",
    "upstream",
    "upstreams",
];

/// The warning for an app whose `[health]` looks like a dependency probe
/// and still restarts the instance when it fails. `None` for any other app.
pub(crate) fn dependency_check_warning(
    namespace: &str,
    name: &str,
    app: &AppSpec,
) -> Option<String> {
    let health = app.health.as_ref()?;
    if health.restart == Some(false) {
        return None;
    }
    let reason = dependency_probe(health)?;
    Some(format!(
        "app {namespace}/{name}: its health check looks like a dependency check ({reason}), \
         and a failing check restarts the instance: when the dependency is down, every \
         replica is restarted in turn and none of them recovers; set `restart = false` in \
         its [health] so a failure only withdraws traffic, or check the app itself"
    ))
}

/// The advice for an app with a `port` and no `[health]`: it gets the
/// implicit TCP check, which decides traffic and never restarts it. `None`
/// for any other app.
pub(crate) fn implicit_check_advice(namespace: &str, name: &str, app: &AppSpec) -> Option<String> {
    if app.health.is_some() {
        return None;
    }
    let port = app.port?;
    Some(format!(
        "app {namespace}/{name}: declares port {port} and no [health], so it gets the \
         implicit check, a TCP connect that routes traffic once the port accepts but never \
         restarts the instance; write a [health] that checks the app itself to have a hung \
         instance restarted"
    ))
}

/// Why `health` looks like a probe of something other than the instance,
/// or `None` when it doesn't.
fn dependency_probe(health: &HealthSpec) -> Option<String> {
    match health.protocol {
        HealthProtocol::Http | HealthProtocol::Https => {
            let path = health.path.as_deref()?;
            names_dependencies(path).then(|| format!("its path {path:?} names dependencies"))
        }
        HealthProtocol::Tcp => None,
        HealthProtocol::Exec => exec_dependency(health.command.as_deref()?),
    }
}

/// Whether a path has a word from [`DEPENDENCY_WORDS`] in it, between any
/// separators: `/health/deps`, `/ready?upstream=1`, `/check-dependencies`.
fn names_dependencies(path: &str) -> bool {
    path.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| DEPENDENCY_WORDS.contains(&word.to_ascii_lowercase().as_str()))
}

/// Why an exec check's command looks like a dependency probe. Words are
/// split on whitespace too, so `sh -c "pg_isready -h db"` is read as well.
fn exec_dependency(command: &[String]) -> Option<String> {
    let words: Vec<&str> = command
        .iter()
        .flat_map(|word| word.split_whitespace())
        .map(|word| word.trim_matches(|c| c == '"' || c == '\''))
        .collect();
    for (index, word) in words.iter().enumerate() {
        let next = words.get(index + 1).copied();
        if let Some(host) = host_in(word, next)
            && !is_local(host)
        {
            return Some(format!("its command reaches {host:?}"));
        }
        if let Some(path) = url_path(word)
            && names_dependencies(path)
        {
            return Some(format!("its command asks for {word:?}"));
        }
    }
    None
}

/// The host a command word names: the value of a host flag (`-h db`,
/// `--host=db`), a libpq `host=db`, a URL's host or a `host:port`.
fn host_in<'a>(word: &'a str, next: Option<&'a str>) -> Option<&'a str> {
    if matches!(word, "-h" | "--host" | "--hostname") {
        return next;
    }
    for prefix in ["--host=", "--hostname=", "host=", "hostaddr="] {
        if let Some(host) = word.strip_prefix(prefix) {
            return Some(host);
        }
    }
    if let Some((_, rest)) = word.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        let host = strip_port(host);
        return (!host.is_empty()).then_some(host);
    }
    let (host, port) = word.rsplit_once(':')?;
    let host_like = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && host.chars().any(|c| c.is_ascii_alphabetic() || c == '.');
    let port_like = !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
    (host_like && port_like).then_some(host)
}

/// `host` without a `:port`, and an IPv6 literal without its brackets.
fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or_default();
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    }
}

/// The path of a URL word, from its first `/` after the host.
fn url_path(word: &str) -> Option<&str> {
    let (_, rest) = word.split_once("://")?;
    rest.find('/').map(|start| &rest[start..])
}

/// Whether `host` is the instance itself: a loopback name or address, or a
/// Unix socket directory (`pg_isready -h /var/run/postgresql`).
fn is_local(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host.starts_with('/')
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.starts_with("127.")
        || host == "::1"
        || host == "0.0.0.0"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(toml: &str) -> AppSpec {
        toml::from_str(&format!("image = \"app:v1\"\nport = 8080\n{toml}")).unwrap()
    }

    fn warning(toml: &str) -> Option<String> {
        dependency_check_warning("default", "api", &app(toml))
    }

    fn exec(command: &str) -> Option<String> {
        warning(&format!(
            "[health]\nprotocol = \"exec\"\ncommand = {command}"
        ))
    }

    #[test]
    fn an_http_check_of_a_dependencies_path_is_warned() {
        for path in [
            "/health/deps",
            "/healthz/dependencies",
            "/ready?upstream=1",
            "/check-Deps",
        ] {
            let warning = warning(&format!("[health]\npath = \"{path}\""))
                .unwrap_or_else(|| panic!("{path} wasn't warned"));
            assert!(
                warning.contains("default/api")
                    && warning.contains(path)
                    && warning.contains("restart = false"),
                "{warning}"
            );
        }
    }

    #[test]
    fn an_http_check_of_the_apps_own_path_is_not_warned() {
        for path in ["/healthz", "/health", "/ready", "/api/depot/health", "/"] {
            assert_eq!(
                warning(&format!("[health]\npath = \"{path}\"")),
                None,
                "{path}"
            );
        }
    }

    #[test]
    fn a_dependency_check_that_never_restarts_is_not_warned() {
        assert_eq!(
            warning("[health]\npath = \"/health/deps\"\nrestart = false"),
            None
        );
        assert_eq!(
            exec("[\"pg_isready\", \"-h\", \"db.internal\"]\nrestart = false"),
            None
        );
    }

    #[test]
    fn an_exec_check_that_reaches_another_host_is_warned() {
        for (command, host) in [
            (r#"["pg_isready", "-h", "db.internal"]"#, "db.internal"),
            (r#"["redis-cli", "--host=cache", "ping"]"#, "cache"),
            (r#"["psql", "host=db port=5432", "-c", "select 1"]"#, "db"),
            (
                r#"["psql", "postgres://app:secret@db.shop.internal:5432/app"]"#,
                "db.shop.internal",
            ),
            (
                r#"["curl", "-f", "http://payments.internal/health"]"#,
                "payments.internal",
            ),
            (r#"["sh", "-c", "nc -z redis:6379"]"#, "redis"),
            (r#"["mysqladmin", "ping", "-h", "$DB_HOST"]"#, "$DB_HOST"),
        ] {
            let warning = exec(command).unwrap_or_else(|| panic!("{command} wasn't warned"));
            assert!(
                warning.contains(&format!("{host:?}")),
                "{command}: {warning}"
            );
        }
    }

    #[test]
    fn an_exec_check_of_its_own_instance_is_not_warned() {
        for command in [
            r#"["pg_isready", "-q"]"#,
            r#"["redis-cli", "ping"]"#,
            r#"["pg_isready", "-h", "/var/run/postgresql"]"#,
            r#"["pg_isready", "-h", "127.0.0.1"]"#,
            r#"["curl", "-f", "http://localhost:8080/healthz"]"#,
            r#"["curl", "-f", "http://[::1]:8080/healthz"]"#,
            r#"["wget", "-q", "-O-", "localhost:8080/ready"]"#,
            r#"["grpc_health_probe", "-addr=:50051"]"#,
            r#"["sh", "-c", "test $(date +%H:%M) != 12:30"]"#,
        ] {
            assert_eq!(exec(command), None, "{command}");
        }
    }

    #[test]
    fn an_exec_check_asking_its_own_instance_about_dependencies_is_warned() {
        let warning = exec(r#"["curl", "-f", "http://localhost:8080/health/deps"]"#).unwrap();
        assert!(warning.contains("/health/deps"), "{warning}");
    }

    #[test]
    fn a_tcp_check_is_never_a_dependency_check() {
        assert_eq!(warning("[health]\nprotocol = \"tcp\""), None);
    }

    #[test]
    fn an_app_with_a_port_and_no_check_is_advised_about_the_implicit_one() {
        let advice = implicit_check_advice("shop", "web", &app("")).unwrap();
        assert!(
            advice.contains("shop/web")
                && advice.contains("port 8080")
                && advice.contains("never restarts"),
            "{advice}"
        );
    }

    #[test]
    fn an_app_with_a_check_or_without_a_port_gets_no_advice() {
        let checked = app("[health]\npath = \"/healthz\"");
        let portless: AppSpec = toml::from_str("image = \"app:v1\"").unwrap();

        assert_eq!(implicit_check_advice("default", "web", &checked), None);
        assert_eq!(implicit_check_advice("default", "worker", &portless), None);
    }
}
