//! The `RELIABURGER_*` variables that stand in for relish's saved context
//! (#2595).
//!
//! `RELIABURGER_ENDPOINT`, `RELIABURGER_TOKEN` and `RELIABURGER_CA_CERT`
//! beat the context in `~/.reliaburger/context.json`, and a shell keeps them
//! long after the cluster they named is gone. This module says which of them
//! are set, which of those actually change what the context would do, and
//! what to tell the operator: when a command has just saved a context, when
//! the cluster answers 401, and in `relish wtf`.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::local_context::LocalContext;

/// One of the variables that override the saved context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Variable {
    /// `RELIABURGER_ENDPOINT`: the node to talk to.
    Endpoint,
    /// `RELIABURGER_TOKEN`: the bearer token to send.
    Token,
    /// `RELIABURGER_CA_CERT`: the CA certificate to trust.
    CaCert,
}

impl Variable {
    /// Its name in the environment.
    pub fn name(self) -> &'static str {
        match self {
            Variable::Endpoint => "RELIABURGER_ENDPOINT",
            Variable::Token => "RELIABURGER_TOKEN",
            Variable::CaCert => "RELIABURGER_CA_CERT",
        }
    }
}

/// What the error says when `RELIABURGER_ENDPOINT` picks a node outside the
/// saved context and no token is set, so relish sent none.
pub const MISSING_TOKEN: &str = "RELIABURGER_ENDPOINT is set but no token is: set RELIABURGER_TOKEN or unset RELIABURGER_ENDPOINT";

/// The connection settings the environment gives. Each is `None` when its
/// variable is unset or blank: an MCP client passes a setting the user left
/// empty as an empty variable (#1695).
///
/// No `Debug`, so a diagnostic can't print the token.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Environment {
    /// `RELIABURGER_ENDPOINT`.
    pub endpoint: Option<String>,
    /// `RELIABURGER_TOKEN`.
    pub token: Option<String>,
    /// `RELIABURGER_CA_CERT`.
    pub ca_cert: Option<PathBuf>,
}

impl Environment {
    /// The variables in this process's environment.
    pub fn from_process() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// The variables `lookup` gives, so a test needn't touch the process's
    /// environment, which every other test shares.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let read =
            |variable: Variable| lookup(variable.name()).filter(|value| !value.trim().is_empty());
        Self {
            endpoint: read(Variable::Endpoint),
            token: read(Variable::Token),
            ca_cert: read(Variable::CaCert).map(PathBuf::from),
        }
    }

    /// The same, without `variable`: a flag on the command line beats it,
    /// so for this command it does nothing.
    pub fn without(mut self, variable: Variable) -> Self {
        match variable {
            Variable::Endpoint => self.endpoint = None,
            Variable::Token => self.token = None,
            Variable::CaCert => self.ca_cert = None,
        }
        self
    }

    /// Every variable that is set.
    pub fn set(&self) -> Vec<Variable> {
        let mut set = Vec::new();
        if self.endpoint.is_some() {
            set.push(Variable::Endpoint);
        }
        if self.token.is_some() {
            set.push(Variable::Token);
        }
        if self.ca_cert.is_some() {
            set.push(Variable::CaCert);
        }
        set
    }

    /// The variables that change what `context` alone would do: set, and
    /// naming something other than the context does. An endpoint that is one
    /// of the context's nodes, the context's own token or its own CA file
    /// changes nothing.
    pub fn overriding(&self, context: &LocalContext) -> Vec<Variable> {
        let mut overriding = Vec::new();
        if let Some(endpoint) = &self.endpoint
            && !context.lists_endpoint(endpoint)
        {
            overriding.push(Variable::Endpoint);
        }
        if let Some(token) = &self.token
            && token.trim() != context.token.trim()
        {
            overriding.push(Variable::Token);
        }
        if let Some(ca_cert) = &self.ca_cert
            && !same_file(ca_cert, &context.ca_cert)
        {
            overriding.push(Variable::CaCert);
        }
        overriding
    }
}

/// Whether two paths name the same file, following symbolic links when both
/// exist.
fn same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Where relish stands with the saved context, for `relish wtf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextOverrides {
    /// Whether there is a saved context at all.
    pub has_context: bool,
    /// The variables that override it.
    pub variables: Vec<Variable>,
}

/// `RELIABURGER_ENDPOINT`, or `RELIABURGER_ENDPOINT and RELIABURGER_TOKEN`,
/// or `A, B and C`.
pub fn names(variables: &[Variable]) -> String {
    let names: Vec<&str> = variables.iter().map(|variable| variable.name()).collect();
    match names.as_slice() {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The shell command that clears `variables`.
pub fn unset_command(variables: &[Variable]) -> String {
    let names: Vec<&str> = variables.iter().map(|variable| variable.name()).collect();
    format!("unset {}", names.join(" "))
}

/// "is set" or "are set", as many as `variables` holds.
fn is_set(variables: &[Variable]) -> &'static str {
    if variables.len() == 1 {
        "is set"
    } else {
        "are set"
    }
}

/// The warning a command gives once it has saved a context that
/// `overriding` takes precedence over, or `None` when nothing does.
pub fn context_warning(overriding: &[Variable]) -> Option<String> {
    if overriding.is_empty() {
        return None;
    }
    Some(format!(
        "{} {} in this shell and relish uses {} in place of the context it just saved; \
         run `{}` to use the new cluster",
        names(overriding),
        is_set(overriding),
        if overriding.len() == 1 { "it" } else { "them" },
        unset_command(overriding),
    ))
}

/// [`context_warning`] for the context saved at `path`, compared with
/// `environment`. `None` when the context can't be read: whoever saved it
/// reports that.
pub fn warning_after_saving(path: &Path, environment: &Environment) -> Option<String> {
    let context = LocalContext::load(path).ok().flatten()?;
    context_warning(&environment.overriding(&context))
}

/// What to say when the cluster answers 401 and `suspects` are set (the
/// variables that override the saved context, or all those set when there's
/// none). `token_sent` is whether relish sent any token at all.
pub fn auth_hint(suspects: &[Variable], token_sent: bool) -> Option<String> {
    if suspects.is_empty() {
        return None;
    }
    if !token_sent && suspects.contains(&Variable::Endpoint) {
        return Some(MISSING_TOKEN.to_string());
    }
    Some(format!(
        "{} {} and override{} relish's saved context, the likely cause; if {} from another \
         cluster, run `{}`",
        names(suspects),
        is_set(suspects),
        if suspects.len() == 1 { "s" } else { "" },
        if suspects.len() == 1 {
            "it's left"
        } else {
            "they're left"
        },
        unset_command(suspects),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(root: &Path) -> LocalContext {
        let ca_cert = root.join("root-ca.crt");
        std::fs::write(&ca_cert, "ca").unwrap();
        LocalContext {
            schema: 1,
            owner: "bare-metal/lab".to_string(),
            endpoint: "https://10.77.0.11:9117".to_string(),
            other_endpoints: vec!["https://10.77.0.12:9117".to_string()],
            last_answered: None,
            token: "rbrg_new".to_string(),
            ca_cert,
            service_endpoints: Default::default(),
        }
    }

    fn environment(pairs: &[(&str, &str)]) -> Environment {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Environment::from_lookup(|name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }

    /// The Wyse lab's shell (#2595): all three left from an earlier cluster.
    fn earlier_cluster() -> Environment {
        environment(&[
            ("RELIABURGER_ENDPOINT", "https://10.0.0.5:9117"),
            ("RELIABURGER_TOKEN", "rbrg_old"),
            ("RELIABURGER_CA_CERT", "/old/root-ca.crt"),
        ])
    }

    #[test]
    fn blank_variables_count_as_unset() {
        let blank = environment(&[
            ("RELIABURGER_ENDPOINT", ""),
            ("RELIABURGER_TOKEN", "  "),
            ("RELIABURGER_CA_CERT", ""),
        ]);
        assert!(blank.set().is_empty());
    }

    #[test]
    fn variables_left_from_another_cluster_all_override_the_context() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            earlier_cluster().overriding(&context(root.path())),
            vec![Variable::Endpoint, Variable::Token, Variable::CaCert]
        );
    }

    #[test]
    fn variables_naming_what_the_context_holds_override_nothing() {
        let root = tempfile::tempdir().unwrap();
        let context = context(root.path());
        let same = environment(&[
            // A trailing slash and the other node are still this cluster.
            ("RELIABURGER_ENDPOINT", "https://10.77.0.12:9117/"),
            ("RELIABURGER_TOKEN", "rbrg_new\n"),
            ("RELIABURGER_CA_CERT", context.ca_cert.to_str().unwrap()),
        ]);
        assert!(same.overriding(&context).is_empty());
    }

    #[test]
    fn a_flag_takes_its_variable_out_of_the_reckoning() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            earlier_cluster()
                .without(Variable::Token)
                .overriding(&context(root.path())),
            vec![Variable::Endpoint, Variable::CaCert]
        );
    }

    #[test]
    fn the_warning_names_every_overriding_variable_and_how_to_clear_them() {
        let warning =
            context_warning(&[Variable::Endpoint, Variable::Token, Variable::CaCert]).unwrap();
        assert_eq!(
            warning,
            "RELIABURGER_ENDPOINT, RELIABURGER_TOKEN and RELIABURGER_CA_CERT are set in this \
             shell and relish uses them in place of the context it just saved; run `unset \
             RELIABURGER_ENDPOINT RELIABURGER_TOKEN RELIABURGER_CA_CERT` to use the new cluster"
        );
        let one = context_warning(&[Variable::Token]).unwrap();
        assert!(
            one.starts_with("RELIABURGER_TOKEN is set in this shell and relish uses it"),
            "{one}"
        );
        assert_eq!(context_warning(&[]), None);
    }

    #[test]
    fn a_saved_context_is_compared_with_the_environment() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("context.json");
        context(root.path()).save(&path).unwrap();
        let warning = warning_after_saving(&path, &earlier_cluster()).unwrap();
        assert!(warning.contains("RELIABURGER_CA_CERT"), "{warning}");
        assert_eq!(warning_after_saving(&path, &Environment::default()), None);
        assert_eq!(
            warning_after_saving(&root.path().join("missing.json"), &earlier_cluster()),
            None
        );
    }

    #[test]
    fn a_401_with_an_endpoint_but_no_token_says_no_token_is_set() {
        assert_eq!(
            auth_hint(&[Variable::Endpoint], false).unwrap(),
            "RELIABURGER_ENDPOINT is set but no token is: set RELIABURGER_TOKEN or unset \
             RELIABURGER_ENDPOINT"
        );
    }

    #[test]
    fn a_401_with_overriding_variables_names_them_as_the_likely_cause() {
        let hint = auth_hint(&[Variable::Endpoint, Variable::Token], true).unwrap();
        assert_eq!(
            hint,
            "RELIABURGER_ENDPOINT and RELIABURGER_TOKEN are set and override relish's saved \
             context, the likely cause; if they're left from another cluster, run `unset \
             RELIABURGER_ENDPOINT RELIABURGER_TOKEN`"
        );
        let one = auth_hint(&[Variable::Token], true).unwrap();
        assert!(
            one.starts_with("RELIABURGER_TOKEN is set and overrides"),
            "{one}"
        );
    }

    #[test]
    fn a_401_with_no_variables_set_adds_nothing() {
        assert_eq!(auth_hint(&[], false), None);
        assert_eq!(auth_hint(&[], true), None);
    }
}
