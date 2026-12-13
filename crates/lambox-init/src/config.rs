//! Settings, read once at start from `LAMBOX_INIT_*` environment variables and the command line.
//! The command after `--` is the app (the image's `CMD`).

use std::time::Duration;

/// How the daemon decides the app is ready, for the platform's `/ready` hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyMode {
    /// `hook` if an app hook port is set, else `tcp` if a ready port is set, else `none`.
    Auto,
    /// The app answers its own `/ready` hook with 200.
    Hook,
    /// The app accepts connections on the ready port.
    Tcp,
    /// Both of the above.
    All,
    /// Ready as soon as the app has been started, or at once when there is no app.
    None,
}

/// What the daemon does when the app exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnChildExit {
    /// Exit with the app's status, so the platform ends the VM, as for any image.
    Exit,
    /// Keep serving and report `app_exited` in health, so a person can look inside.
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bind: String,
    pub port: u16,
    pub app_hook_port: Option<u16>,
    pub ready_mode: ReadyMode,
    pub ready_tcp_port: Option<u16>,
    pub on_child_exit: OnChildExit,
    /// Budget for forwarding a runtime hook. Must stay under the platform's 60 s.
    pub hook_timeout: Duration,
    /// The app's command line. Empty means a sandbox with no app.
    pub app_argv: Vec<String>,
    /// User for execs that name none. Unset means the daemon's own user.
    pub default_user: Option<String>,
    /// Output kept per exec and per channel, in bytes.
    pub exec_ring_bytes: usize,
    /// Most members one tar upload or download may hold.
    pub fs_max_members: u64,
    /// Most file content bytes one tar or file transfer may carry.
    pub fs_max_bytes: u64,
    /// Most TCP tunnels open at once.
    pub tcp_max_tunnels: usize,
    /// Guest ports a TCP tunnel may reach, as inclusive ranges. `None` allows every port.
    pub tcp_allowed_ports: Option<Vec<(u16, u16)>>,
    /// Most execs running at once.
    pub exec_max: usize,
    /// Loopback port of the sessions' AWS credentials endpoint, opened with the first session
    /// that has AWS credentials.
    pub creds_port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".into(),
            port: 9100,
            app_hook_port: None,
            ready_mode: ReadyMode::Auto,
            ready_tcp_port: None,
            on_child_exit: OnChildExit::Exit,
            hook_timeout: Duration::from_secs(50),
            app_argv: Vec::new(),
            default_user: None,
            exec_ring_bytes: 8 * 1024 * 1024,
            fs_max_members: 1_000_000,
            fs_max_bytes: 8 * 1024 * 1024 * 1024,
            tcp_max_tunnels: 64,
            tcp_allowed_ports: None,
            exec_max: 16,
            creds_port: 9180,
        }
    }
}

pub const ENV_PREFIX: &str = "LAMBOX_INIT_";

fn number<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("{ENV_PREFIX}{name}={value:?} is not a valid number"))
}

/// Parse a port list such as `8081,9000-9010`: one or more ports or inclusive ranges.
fn port_list(value: &str) -> Result<Vec<(u16, u16)>, String> {
    let bad = |why: &str| {
        format!(
            "{ENV_PREFIX}TCP_ALLOWED_PORTS={value:?}: {why} (expected ports or ranges such as \"8081,9000-9010\")"
        )
    };
    let port = |text: &str| match text.trim().parse::<u16>() {
        Ok(p) if p != 0 => Ok(p),
        _ => Err(bad(&format!(
            "{:?} is not a port from 1 to 65535",
            text.trim()
        ))),
    };
    value
        .split(',')
        .map(|item| match item.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (port(a)?, port(b)?);
                if a > b {
                    return Err(bad(&format!("the range {a}-{b} runs backwards")));
                }
                Ok((a, b))
            }
            None => port(item).map(|p| (p, p)),
        })
        .collect()
}

impl Config {
    /// Whether a TCP tunnel may reach `port`, under `TCP_ALLOWED_PORTS`.
    pub fn tcp_port_allowed(&self, port: u16) -> bool {
        self.tcp_allowed_ports
            .as_ref()
            .is_none_or(|ranges| ranges.iter().any(|&(a, b)| (a..=b).contains(&port)))
    }

    /// Build the configuration from a lookup for the suffix of each `LAMBOX_INIT_` variable
    /// (for example `PORT`) and the process arguments after the program name.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
        args: &[String],
    ) -> Result<Self, String> {
        let mut config = Self::default();
        if let Some(v) = get("BIND") {
            config.bind = v;
        }
        if let Some(v) = get("PORT") {
            config.port = number("PORT", &v)?;
        }
        if let Some(v) = get("CREDS_PORT") {
            config.creds_port = number("CREDS_PORT", &v)?;
        }
        if let Some(v) = get("APP_HOOK_PORT") {
            config.app_hook_port = Some(number("APP_HOOK_PORT", &v)?);
        }
        if let Some(v) = get("READY_TCP_PORT") {
            config.ready_tcp_port = Some(number("READY_TCP_PORT", &v)?);
        }
        if let Some(v) = get("READY_MODE") {
            config.ready_mode = match v.as_str() {
                "auto" => ReadyMode::Auto,
                "hook" => ReadyMode::Hook,
                "tcp" => ReadyMode::Tcp,
                "all" => ReadyMode::All,
                "none" => ReadyMode::None,
                other => {
                    return Err(format!(
                        "{ENV_PREFIX}READY_MODE={other:?}: expected auto, hook, tcp, all or none"
                    ));
                }
            };
        }
        if let Some(v) = get("ON_CHILD_EXIT") {
            config.on_child_exit = match v.as_str() {
                "exit" => OnChildExit::Exit,
                "keep" => OnChildExit::Keep,
                other => {
                    return Err(format!(
                        "{ENV_PREFIX}ON_CHILD_EXIT={other:?}: expected exit or keep"
                    ));
                }
            };
        }
        if let Some(v) = get("DEFAULT_USER") {
            config.default_user = Some(v).filter(|u| !u.is_empty());
        }
        if let Some(v) = get("EXEC_RING_BYTES") {
            config.exec_ring_bytes = number("EXEC_RING_BYTES", &v)?;
            if config.exec_ring_bytes == 0 {
                return Err(format!("{ENV_PREFIX}EXEC_RING_BYTES must be above 0"));
            }
        }
        if let Some(v) = get("FS_MAX_MEMBERS") {
            config.fs_max_members = number("FS_MAX_MEMBERS", &v)?;
        }
        if let Some(v) = get("FS_MAX_BYTES") {
            config.fs_max_bytes = number("FS_MAX_BYTES", &v)?;
        }
        if let Some(v) = get("EXEC_MAX") {
            config.exec_max = number("EXEC_MAX", &v)?;
        }
        if let Some(v) = get("TCP_MAX_TUNNELS") {
            config.tcp_max_tunnels = number("TCP_MAX_TUNNELS", &v)?;
        }
        if let Some(v) = get("TCP_ALLOWED_PORTS") {
            config.tcp_allowed_ports = Some(port_list(&v)?);
        }
        if let Some(v) = get("HOOK_TIMEOUT_SEC") {
            config.hook_timeout = Duration::from_secs(number("HOOK_TIMEOUT_SEC", &v)?);
        }
        // The app is whatever follows `--`. The image's ENTRYPOINT is `lambox-init --`, so the
        // image's CMD arrives here.
        config.app_argv = match args.iter().position(|a| a == "--") {
            Some(i) => args[i + 1..].to_vec(),
            None => Vec::new(),
        };
        if config.app_hook_port == Some(config.port) {
            return Err(format!(
                "{ENV_PREFIX}APP_HOOK_PORT equals {ENV_PREFIX}PORT ({}): the daemon would forward hooks to itself",
                config.port
            ));
        }
        Ok(config)
    }

    /// The mode `Auto` resolves to.
    pub fn effective_ready_mode(&self) -> ReadyMode {
        match self.ready_mode {
            ReadyMode::Auto if self.app_hook_port.is_some() => ReadyMode::Hook,
            ReadyMode::Auto if self.ready_tcp_port.is_some() => ReadyMode::Tcp,
            ReadyMode::Auto => ReadyMode::None,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(vars: &[(&str, &str)], args: &[&str]) -> Result<Config, String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        Config::from_lookup(|k| map.get(k).cloned(), &args)
    }

    #[test]
    fn defaults_match_the_design() {
        let c = config(&[], &["lambox-init", "--"]).unwrap();
        assert_eq!((c.port, c.bind.as_str()), (9100, "127.0.0.1"));
        assert_eq!(c.on_child_exit, OnChildExit::Exit);
        assert_eq!(c.hook_timeout, Duration::from_secs(50));
        assert!(c.app_argv.is_empty());
        assert_eq!(c.effective_ready_mode(), ReadyMode::None);
    }

    #[test]
    fn the_app_is_everything_after_the_double_dash() {
        let c = config(
            &[],
            &["lambox-init", "--", "python", "/app/server.py", "--flag"],
        )
        .unwrap();
        assert_eq!(c.app_argv, ["python", "/app/server.py", "--flag"]);
    }

    #[test]
    fn auto_prefers_the_hook_then_the_tcp_port_then_nothing() {
        let hook = config(
            &[("APP_HOOK_PORT", "8081"), ("READY_TCP_PORT", "8080")],
            &["x", "--"],
        )
        .unwrap();
        assert_eq!(hook.effective_ready_mode(), ReadyMode::Hook);
        let tcp = config(&[("READY_TCP_PORT", "8080")], &["x", "--"]).unwrap();
        assert_eq!(tcp.effective_ready_mode(), ReadyMode::Tcp);
    }

    #[test]
    fn explicit_modes_and_numbers_are_parsed_and_junk_is_refused() {
        assert_eq!(
            config(&[("READY_MODE", "all")], &["x"]).unwrap().ready_mode,
            ReadyMode::All
        );
        assert_eq!(
            config(&[("ON_CHILD_EXIT", "keep")], &["x"])
                .unwrap()
                .on_child_exit,
            OnChildExit::Keep
        );
        assert!(
            config(&[("PORT", "http")], &["x"])
                .unwrap_err()
                .contains("PORT")
        );
        assert!(config(&[("READY_MODE", "maybe")], &["x"]).is_err());
        assert!(config(&[("ON_CHILD_EXIT", "stay")], &["x"]).is_err());
    }

    #[test]
    fn forwarding_hooks_to_the_daemon_itself_is_refused() {
        let err = config(&[("PORT", "9100"), ("APP_HOOK_PORT", "9100")], &["x"]).unwrap_err();
        assert!(err.contains("forward hooks to itself"));
    }

    #[test]
    fn every_setting_is_read_from_its_variable() {
        let c = config(
            &[
                ("BIND", "0.0.0.0"),
                ("PORT", "9200"),
                ("CREDS_PORT", "9280"),
                ("DEFAULT_USER", "agent"),
                ("EXEC_RING_BYTES", "1024"),
                ("FS_MAX_MEMBERS", "10"),
                ("FS_MAX_BYTES", " 2048 "),
                ("EXEC_MAX", "3"),
                ("TCP_MAX_TUNNELS", "4"),
                ("HOOK_TIMEOUT_SEC", "20"),
                ("READY_MODE", "tcp"),
            ],
            &["x"],
        )
        .unwrap();
        assert_eq!(
            (c.bind.as_str(), c.port, c.creds_port),
            ("0.0.0.0", 9200, 9280)
        );
        assert_eq!(c.default_user.as_deref(), Some("agent"));
        assert_eq!(
            (c.exec_ring_bytes, c.fs_max_members, c.fs_max_bytes),
            (1024, 10, 2048)
        );
        assert_eq!((c.exec_max, c.tcp_max_tunnels), (3, 4));
        assert_eq!(c.hook_timeout, Duration::from_secs(20));
        assert_eq!(c.effective_ready_mode(), ReadyMode::Tcp);
        assert_eq!(c.ready_mode, ReadyMode::Tcp);
        // An empty default user means none.
        assert_eq!(
            config(&[("DEFAULT_USER", "")], &["x"])
                .unwrap()
                .default_user,
            None
        );
    }

    #[test]
    fn bad_numbers_name_their_variable() {
        for name in [
            "CREDS_PORT",
            "APP_HOOK_PORT",
            "READY_TCP_PORT",
            "EXEC_RING_BYTES",
            "FS_MAX_MEMBERS",
            "FS_MAX_BYTES",
            "EXEC_MAX",
            "TCP_MAX_TUNNELS",
            "HOOK_TIMEOUT_SEC",
        ] {
            let err = config(&[(name, "many")], &["x"]).unwrap_err();
            assert!(err.contains(name), "{name}: {err}");
        }
        assert!(
            config(&[("EXEC_RING_BYTES", "0")], &["x"])
                .unwrap_err()
                .contains("above 0")
        );
        assert_eq!(
            config(&[("READY_MODE", "none")], &["x"])
                .unwrap()
                .ready_mode,
            ReadyMode::None
        );
        assert_eq!(
            config(&[("READY_MODE", "hook")], &["x"])
                .unwrap()
                .ready_mode,
            ReadyMode::Hook
        );
    }

    #[test]
    fn unset_tcp_allowed_ports_allows_every_port() {
        let c = config(&[], &["x"]).unwrap();
        assert_eq!(c.tcp_allowed_ports, None);
        assert!(c.tcp_port_allowed(1) && c.tcp_port_allowed(65535));
    }

    #[test]
    fn tcp_allowed_ports_take_ports_and_ranges() {
        let c = config(&[("TCP_ALLOWED_PORTS", "8081, 9000-9010,443")], &["x"]).unwrap();
        assert_eq!(
            c.tcp_allowed_ports,
            Some(vec![(8081, 8081), (9000, 9010), (443, 443)])
        );
        for port in [8081, 9000, 9005, 9010, 443] {
            assert!(c.tcp_port_allowed(port), "{port}");
        }
        for port in [8080, 8082, 8999, 9011, 442, 444] {
            assert!(!c.tcp_port_allowed(port), "{port}");
        }
    }

    #[test]
    fn a_malformed_tcp_allowed_ports_fails_naming_the_variable() {
        for bad in [
            "",
            "8081,",
            ",8081",
            "0",
            "65536",
            "http",
            "9010-9000",
            "9000-",
            "-9000",
            "1-2-3",
            "80 81",
        ] {
            let err = config(&[("TCP_ALLOWED_PORTS", bad)], &["x"]).unwrap_err();
            assert!(
                err.contains("LAMBOX_INIT_TCP_ALLOWED_PORTS"),
                "{bad:?}: {err}"
            );
        }
    }
}
