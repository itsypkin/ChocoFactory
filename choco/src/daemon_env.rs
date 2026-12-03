//! The optional `daemon.env` setting in `config.yaml` (#409): the environment
//! `choco` launches `chocofactoryd` with. `server::start_daemon`, the one place
//! a daemon is launched, applies it, so `start`, `restart` and `update` agree.
//! The daemon itself never reads it.
//!
//! No error here quotes anything from the file: a value in it may be a secret.

use std::fmt;
use std::path::Path;
use std::process::Command;

use serde::de::{Deserialize, Deserializer, Error as _, IgnoredAny, MapAccess, Visitor};
use serde_yaml::Value;

/// The default is the absent setting: nothing cleared or set, so the daemon
/// inherits the caller's environment.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct DaemonEnv {
    clear: bool,
    pass: Vec<String>,
    set: Vec<(String, String)>,
}

impl DaemonEnv {
    /// Reads `daemon.env` from the config file at `path`. Only a file that
    /// isn't there counts as no setting; any other failure is an error.
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("cannot read {shown} for daemon.env: {e}")),
        };
        serde_yaml::from_str::<IgnoredAny>(&raw)
            .map_err(|e| format!("cannot parse {shown}: not valid YAML{}", at(&e)))?;
        let Root(daemon) = serde_yaml::from_str(&raw).map_err(|e| {
            format!(
                "cannot parse {shown}: the top level must be a mapping, and no key under `daemon` may repeat{}",
                at(&e)
            )
        })?;
        match daemon {
            Some(daemon) => Self::from_node(&daemon)
                .map_err(|problem| format!("invalid setting in {shown}: {problem}")),
            None => Ok(Self::default()),
        }
    }

    /// `daemon` is the node under the top-level `daemon` key. Matched on the
    /// node's own variant, so a tagged node is never read through its tag and
    /// a number or boolean is never taken for a string.
    fn from_node(daemon: &Value) -> Result<Self, &'static str> {
        let env = match daemon {
            Value::Null => return Ok(Self::default()),
            Value::Mapping(daemon) => daemon.get("env"),
            _ => return Err("daemon must be a mapping"),
        };
        let env = match env {
            None | Some(Value::Null) => return Ok(Self::default()),
            Some(Value::Mapping(env)) => env,
            Some(_) => return Err("daemon.env must be a mapping"),
        };
        let mut out = Self::default();
        for (key, value) in env {
            let Value::String(key) = key else {
                return Err(UNKNOWN_KEY);
            };
            match key.as_str() {
                "clear" => {
                    out.clear = match value {
                        Value::Bool(clear) => *clear,
                        _ => return Err("daemon.env.clear must be true or false"),
                    }
                }
                "pass" => {
                    out.pass = match value {
                        Value::Sequence(names) => names
                            .iter()
                            .map(|name| string(name, "daemon.env.pass entries must be strings"))
                            .collect::<Result<_, _>>()?,
                        _ => return Err("daemon.env.pass must be a list of variable names"),
                    }
                }
                "set" => {
                    out.set = match value {
                        Value::Mapping(set) => set
                            .iter()
                            .map(|(name, value)| {
                                Ok((
                                    string(name, "daemon.env.set names must be strings")?,
                                    string(
                                        value,
                                        "daemon.env.set values must be strings (quote a number or a boolean; write an empty value as \"\")",
                                    )?,
                                ))
                            })
                            .collect::<Result<_, &'static str>>()?,
                        _ => return Err("daemon.env.set must be a mapping of names to strings"),
                    }
                }
                _ => return Err(UNKNOWN_KEY),
            }
        }
        Ok(out)
    }

    /// Applies the setting to the daemon's command. Anything the caller sets on
    /// `cmd` afterwards wins over it.
    pub(crate) fn apply(&self, cmd: &mut Command) {
        if self.clear {
            cmd.env_clear();
            for name in &self.pass {
                if let Some(value) = std::env::var_os(name) {
                    cmd.env(name, value);
                }
            }
        }
        for (name, value) in &self.set {
            cmd.env(name, value);
        }
    }
}

const UNKNOWN_KEY: &str = "daemon.env has an unknown key; its keys are clear, pass and set";

fn string(node: &Value, problem: &'static str) -> Result<String, &'static str> {
    match node {
        Value::String(text) => Ok(text.clone()),
        _ => Err(problem),
    }
}

/// Where YAML says an error is. The error's own text is never used: it can
/// quote the file.
fn at(e: &serde_yaml::Error) -> String {
    e.location()
        .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
        .unwrap_or_default()
}

/// The top level of `config.yaml`, reading only `daemon`. Every other key is
/// skipped unread, so the daemon's own settings are not judged here.
struct Root(Option<Value>);

impl<'de> Deserialize<'de> for Root {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RootVisitor;

        impl<'de> Visitor<'de> for RootVisitor {
            type Value = Root;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a mapping")
            }

            // An empty or `null` document.
            fn visit_none<E>(self) -> Result<Root, E> {
                Ok(Root(None))
            }

            fn visit_unit<E>(self) -> Result<Root, E> {
                Ok(Root(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Root, A::Error> {
                let mut daemon = None;
                while let Some(key) = map.next_key::<Value>()? {
                    if key.as_str() != Some("daemon") {
                        map.next_value::<IgnoredAny>()?;
                    } else if daemon.replace(map.next_value()?).is_some() {
                        return Err(A::Error::duplicate_field("daemon"));
                    }
                }
                Ok(Root(daemon))
            }
        }

        deserializer.deserialize_any(RootVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("choco-daemon-env-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn load(&self, contents: impl AsRef<[u8]>) -> Result<DaemonEnv, String> {
            let path = self.0.join("config.yaml");
            std::fs::write(&path, contents).unwrap();
            DaemonEnv::load(&path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_absent_setting_loads_as_inheritance() {
        let dir = TempDir::new("absent");
        for missing in ["config.yaml", "deleted/config.yaml"] {
            assert_eq!(
                DaemonEnv::load(&dir.0.join(missing)),
                Ok(DaemonEnv::default())
            );
        }
        for body in [
            "",
            "# nothing here\n",
            "~\n",
            "null\n",
            "{}\n",
            "daemon:\n",
            "daemon: {}\n",
            "daemon: {other: 1}\n",
            "daemon:\n  env:\n",
            "daemon: {env: ~}\n",
            "daemon: {env: {}}\n",
            // The daemon's own settings are not judged here.
            "roles: [not, a, map]\nmax_agents: two\n",
            "x: 1\nx: 2\nroles: {a: {}, a: {}}\n",
        ] {
            assert_eq!(dir.load(body), Ok(DaemonEnv::default()), "{body:?}");
        }
    }

    #[test]
    fn missing_members_default_and_quoted_scalars_are_strings() {
        let dir = TempDir::new("valid");
        assert_eq!(
            dir.load("max_agents: 2\ndaemon: {env: {set: {A: \"123\", \"true\": \"\"}}}\n"),
            Ok(DaemonEnv {
                clear: false,
                pass: Vec::new(),
                set: vec![("A".into(), "123".into()), ("true".into(), "".into())],
            })
        );
        assert_eq!(
            dir.load("daemon: {env: {clear: true}}\n"),
            Ok(DaemonEnv {
                clear: true,
                ..DaemonEnv::default()
            })
        );
        assert_eq!(
            dir.load("daemon: {env: {pass: [HOME, \"null\"]}}\n"),
            Ok(DaemonEnv {
                pass: vec!["HOME".into(), "null".into()],
                ..DaemonEnv::default()
            })
        );
    }

    #[test]
    fn invalid_settings_are_refused_naming_the_field_and_no_value() {
        let dir = TempDir::new("invalid");
        let path = dir.0.join("config.yaml").display().to_string();
        let env = |body: &str| format!("daemon:\n  env: {{{body}}}\n");
        let mut cases: Vec<(String, &str)> = Vec::new();
        for body in ["[s3cret]", "s3cret", "4242"] {
            cases.push((body.into(), "the top level must be a mapping"));
            cases.push((format!("daemon: {body}"), "daemon must be a mapping"));
            cases.push((
                format!("daemon: {{env: {body}}}"),
                "daemon.env must be a mapping",
            ));
        }
        for clear in ["~", "\"true\"", "yes", "4242", "[s3cret]", "{s3cret: 1}"] {
            cases.push((
                env(&format!("clear: {clear}")),
                "clear must be true or false",
            ));
        }
        cases.push((env("clear: !s3cret true"), "clear must be true or false"));
        for pass in ["~", "s3cret", "{s3cret: s3cret}"] {
            cases.push((env(&format!("pass: {pass}")), "pass must be a list"));
        }
        for entry in ["~", "4242", "true"] {
            cases.push((
                env(&format!("pass: [HOME, {entry}]")),
                "pass entries must be strings",
            ));
        }
        for set in ["~", "s3cret", "4242", "[s3cret]"] {
            cases.push((env(&format!("set: {set}")), "set must be a mapping"));
        }
        for name in ["~", "4242", "true"] {
            cases.push((
                env(&format!("set: {{A: b, {name}: s3cret}}")),
                "set names must be strings",
            ));
        }
        for value in ["~", "4242", "true", "[s3cret]", "{s3cret: s3cret}"] {
            cases.push((
                env(&format!("set: {{A: b, B: {value}}}")),
                "set values must be strings",
            ));
        }
        for body in ["claer: true", "clear: true, s3cret: x", "4242: s3cret"] {
            cases.push((env(body), "unknown key"));
        }
        cases.push((env("set: {A: s3cret"), "not valid YAML (line "));
        cases.push(("roles: [s3cret\n".into(), "not valid YAML (line "));
        cases.push((
            env("set: {A: s3cret, A: s3cret}"),
            "no key under `daemon` may repeat",
        ));
        cases.push((
            "daemon: {}\ndaemon: {env: {clear: true}}\n".into(),
            "no key under `daemon` may repeat",
        ));
        for (body, expected) in &cases {
            let err = dir.load(body).expect_err(body);
            assert!(err.contains(&path), "{body:?}: {err}");
            assert!(err.contains(expected), "{body:?}: {err}");
            // The path holds a pid, so it is left out of the search.
            let rest = err.replace(&path, "");
            assert!(
                !rest.contains("s3cret") && !rest.contains("4242"),
                "{body:?} disclosed a value: {err}"
            );
        }
    }

    #[test]
    fn an_unreadable_or_non_utf8_config_is_an_error() {
        let dir = TempDir::new("unreadable");
        let err = dir.load(b"daemon: \xff\n").unwrap_err();
        assert!(
            err.starts_with("cannot read ") && err.contains("UTF-8"),
            "{err}"
        );
        // A directory at the path makes the read fail without chmod.
        let as_dir = dir.0.join("as-dir");
        std::fs::create_dir(&as_dir).unwrap();
        let err = DaemonEnv::load(&as_dir).unwrap_err();
        assert!(
            err.contains(&format!("cannot read {}", as_dir.display())),
            "{err}"
        );
    }
}
